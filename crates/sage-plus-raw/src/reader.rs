use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

use crate::binary_reader::BinaryReader;
use crate::error::{Error, Result};
use crate::error_log::ErrorEntry;
use crate::generic_data::{GenericDataHeader, GenericRecord};
use crate::header::FileHeader;
use crate::metadata::{ScanParams, ScanTrailer, StatusLogEntry, StatusLogRecord};
use crate::raw_file_info::RawFileInfo;
use crate::run_header::RunHeader;
use crate::scan_data::{
    read_flat_peaks, read_scan_srm_v66, search_v63_transition, Peak, ScanDataPacket,
};
use crate::scan_event::{ScanEvent, ScanEventPreamble};
use crate::scan_index::ScanIndexEntry;
use crate::seq_row::SeqRow;

/// The records on the acquisition's time axis: the longest run of
/// consecutive records whose times never decrease.
///
/// Most files hold one such run. Some hold extra records whose times restart
/// from zero partway through the log: a block of records written before the
/// acquisition on an earlier clock (seen on Orbitrap Fusion and Fusion Lumos
/// files), or a single trailing record with time zero (seen on a TSQ Quantum
/// file). Those records stay in the log but are not matched to scans.
fn status_log_time_axis(records: &[StatusLogRecord]) -> std::ops::Range<usize> {
    let mut best = 0..0;
    let mut start = 0;
    for i in 1..=records.len() {
        if i == records.len() || records[i].time < records[i - 1].time {
            if i - start > best.len() {
                best = start..i;
            }
            start = i;
        }
    }
    best
}

/// The last record of `axis` (non-decreasing times) written at or before
/// `rt` minutes.
fn status_log_at(axis: &[StatusLogRecord], rt: f64) -> Option<&StatusLogRecord> {
    // Record times are stored as f32: compare at that precision so a record
    // written at the scan's own start time counts as at or before it.
    let rt = rt as f32;
    let n = axis.partition_point(|rec| rec.time <= rt);
    n.checked_sub(1).map(|i| &axis[i])
}

/// Number of PascalStringWin32 fields in the InstID block: two model
/// strings, serial number, software version and four tags.
const INST_ID_STRINGS: usize = 8;

/// Decode the instrument status log of the MS controller.
///
/// Layout: the InstID block directly follows the RunHeader, the status-log
/// `GenericDataHeader` directly follows InstID, and the header ends exactly
/// at the run header's `inst_log_addr`, which is where the records start.
/// Each record is a Float32 time (minutes) followed by the header's fields;
/// the records end exactly at `error_log_addr`. Both boundaries are checked
/// so a layout this decoder does not understand is reported instead of
/// producing misaligned values.
///
/// `keep_records` is [`OpenOptions::keep_instrument_log`]: with it off the
/// records are not read, and only the two boundaries are checked.
///
/// Layout source: Finnigan-0.0206d on CPAN (Gene Selkov,
/// `Finnigan::InstrumentLogRecord`, `uf-log`); the time unit and the
/// boundaries are measured on the public corpus (upstream OpenTFRaw
/// e5f4aff).
fn read_status_log<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    run_header_end: u64,
    inst_log_addr: u64,
    n_records: u32,
    error_log_addr: u64,
    keep_records: bool,
) -> std::result::Result<(GenericDataHeader, Vec<StatusLogRecord>), String> {
    let header = (|| -> Result<Option<GenericDataHeader>> {
        r.seek_to(run_header_end)?;
        r.skip(12)?;
        for _ in 0..INST_ID_STRINGS {
            r.read_pascal_string()?;
        }
        GenericDataHeader::try_read(r)
    })()
    .map_err(|e| format!("status-log header after the instrument ID block: {e}"))?
    .ok_or_else(|| {
        format!(
            "no status-log header after the instrument ID block at {:#x}",
            r.position()
        )
    })?;
    if r.position() != inst_log_addr {
        return Err(format!(
            "status-log header ends at {:#x}, but the run header puts the records at {:#x}",
            r.position(),
            inst_log_addr
        ));
    }
    let record_size = 4 + header.fixed_record_size() as u64;
    let records = (|| -> Result<Vec<StatusLogRecord>> {
        r.check_count(n_records as u64, record_size)?;
        if !keep_records {
            // The records are not parsed, but the stream they occupy is
            // still bounded and its end still has to line up below.
            r.seek_to(inst_log_addr + n_records as u64 * record_size)?;
            return Ok(Vec::new());
        }
        let mut records = Vec::with_capacity(n_records as usize);
        for _ in 0..n_records {
            let time = r.read_f32()?;
            let record = GenericRecord::read(r, &header)?;
            records.push(StatusLogRecord { time, record });
        }
        Ok(records)
    })()
    .map_err(|e| format!("status-log records at {inst_log_addr:#x}: {e}"))?;
    if r.position() != error_log_addr {
        return Err(format!(
            "{n_records} status-log records of {record_size} bytes end at {:#x}, \
             but the error log starts at {:#x}",
            r.position(),
            error_log_addr
        ));
    }
    if let Some(rec) = records.iter().find(|rec| !rec.time.is_finite()) {
        return Err(format!("status-log time is not finite: {}", rec.time));
    }
    Ok((header, records))
}

/// Model strings from the InstID block that follows the MS controller's
/// RunHeader (`docs/docs/format/03-raw-file-info.md` section 11), most
/// specific first: `model[2]` always names the model, while `model[1]` is
/// sometimes empty or a longer label.
fn read_inst_id_models<R: Read + Seek>(r: &mut BinaryReader<R>, addr: u64) -> Result<Vec<String>> {
    // Model names are short; a larger count means this is not an InstID block.
    const MAX_MODEL_CHARS: u32 = 256;
    r.seek_to(addr)?;
    for _ in 0..3 {
        r.read_u32()?;
    }
    let mut models = Vec::with_capacity(2);
    for _ in 0..2 {
        let start = r.position();
        if r.read_u32()? > MAX_MODEL_CHARS {
            return Ok(Vec::new());
        }
        r.seek_to(start)?;
        models.push(r.read_pascal_string()?);
    }
    models.reverse();
    Ok(models)
}

/// Compute the number of scans from the run header's declared first/last
/// scan numbers.
///
/// Both inputs are untrusted u32 values read straight from the file, so
/// `last_scan - first_scan` can be as large as `u32::MAX` (e.g.
/// `first_scan == 0`, `last_scan == u32::MAX`); the `+ 1` therefore
/// saturates rather than wrapping or panicking. Any resulting oversized
/// value is caught by `BinaryReader::check_count` before it can drive an
/// allocation.
fn compute_num_scans(first_scan: u32, last_scan: u32) -> u32 {
    if last_scan >= first_scan {
        (last_scan - first_scan).saturating_add(1)
    } else {
        0
    }
}

/// Convert a 1-based scan number to a `scan_index` array offset, or `None`
/// if `scan_number` is below `first_scan_number` (a plain subtraction here
/// would underflow rather than simply being "out of range" - both
/// `scan_number` and `first_scan_number` can be arbitrary/untrusted values).
fn scan_number_to_index(scan_number: u32, first_scan_number: u32) -> Option<usize> {
    scan_number
        .checked_sub(first_scan_number)
        .map(|v| v as usize)
}

/// A parsed Thermo Fisher RAW file.
pub struct RawFileReader {
    pub header: FileHeader,
    pub seq_row: SeqRow,
    pub raw_file_info: RawFileInfo,
    pub run_header: RunHeader,
    pub scan_index: Vec<ScanIndexEntry>,
    pub scan_events: Vec<ScanEvent>,
    pub scan_parameters_header: GenericDataHeader,
    /// Every per-scan trailer record, when the reader was asked to keep them
    /// ([`OpenOptions::keep_scan_parameters`], off by default). Empty when it
    /// was not; [`Self::scan_trailers`] then still holds what decoding reads,
    /// and [`Self::scan_params`] says so instead of reporting a missing
    /// record.
    ///
    /// Decoding reads [`Self::scan_trailers`], which is taken out of these
    /// records while the file is opened, so editing a record here does not
    /// change what a later [`crate::scan_metadata`] or filter string says.
    /// Edit the matching [`ScanTrailer`] for that.
    pub scan_parameters: Vec<GenericRecord>,
    /// The trailer values decoding each scan reads, one row per scan, taken
    /// out of [`Self::scan_parameters`] while the file was opened. Empty for
    /// a file with no trailer stream.
    pub scan_trailers: Vec<ScanTrailer>,
    pub error_log: Vec<ErrorEntry>,
    // Instrument log uses same structure
    pub inst_log_header: GenericDataHeader,
    /// Instrument status-log records in file order, when the reader was asked
    /// to keep them ([`OpenOptions::keep_instrument_log`], off by default).
    /// Empty when it was not, and [`Self::status_log_entry`] says so instead
    /// of reporting a missing record.
    pub inst_log: Vec<StatusLogRecord>,
    /// The records of [`Self::inst_log`] on the acquisition's time axis
    /// (times never decrease within it); only these are matched to scans.
    /// Records outside it belong to another clock, such as a block written
    /// before the acquisition started.
    pub inst_log_time_axis: std::ops::Range<usize>,
    /// Why the status log could not be decoded, or `None` when it was decoded
    /// (possibly with zero records, or with the records left unparsed). When
    /// set, [`Self::inst_log`] is empty and every status-log accessor fails.
    pub status_log_error: Option<String>,
    /// What this reader was asked to keep, so an accessor can tell a record
    /// that was never read from one the file does not have.
    options: OpenOptions,
    /// Raw file version from the header.
    pub version: u32,
    /// Number of scans.
    pub num_scans: u32,
    /// Total length of the file in bytes, read once while opening it.
    ///
    /// Per-scan readers are built with this instead of asking the file its
    /// length again, which costs a seek to the end and back per scan.
    pub file_len: u64,
    /// Data stream base address (for computing absolute scan offsets).
    pub data_addr: u64,
    /// True if scan data uses flat-peak format (TSQ/SRM) instead of PacketHeader.
    pub flat_peaks: bool,
    /// Detected scan-data encoding (the format used by [`Self::read_scan_peaks`]).
    pub scan_format: crate::scan_format::ScanDataFormat,
    /// Detected device family (informational).
    pub device_family: crate::device::DeviceFamily,
    /// Canonical instrument model name if one was detected in the file's
    /// metadata region (e.g. `"Orbitrap Fusion Lumos"`). `None` means only
    /// the coarse family could be inferred.
    pub instrument_model: Option<&'static str>,
    /// For SRM (flat-peak) files: maps scan_event index → Q1 precursor mass (m/z).
    ///
    /// Populated at open time by scanning the method/transition table stored
    /// in the pre-scan-data header region. Empty for non-SRM instruments.
    pub srm_q1_by_event: HashMap<u16, f64>,
    /// For SRM (flat-peak) files: maps scan_event index → Q3 isolation window pairs (lo, hi) in m/z.
    ///
    /// Populated at open time by reading the Q3 window table from the first scan record
    /// of each unique scan event class. Empty for non-SRM instruments.
    pub srm_q3_windows: HashMap<u16, Vec<(f32, f32)>>,
    /// For SRM (flat-peak) files: maps scan_event index → collision energy (eV).
    ///
    /// Populated from the v63 transition table at open time.  For v66 files the
    /// collision energy is read from per-scan parameters instead, so this map is
    /// empty for v66/TSQ Altis files.
    pub srm_ce_by_event: HashMap<u16, f64>,
    /// Declared source CID energy (eV), keyed by the method XML's one-based
    /// (segment, event) IDs. Applied only with explicit matching trailer IDs.
    pub source_cid_by_method_event: std::collections::BTreeMap<(u16, u16), f64>,
}

// -- Multi-controller metadata --

/// Inferred controller kind. The reader decodes no controller-type code, so
/// it only separates the MS controller from every other controller
/// (upstream OpenTFRaw b2418f2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ControllerType {
    /// A controller whose run header has MS scan data.
    Ms,
    /// Any other controller (for example a UV or analog detector channel).
    Other,
}

impl ControllerType {
    fn from_nsegs_ntrailer(ntrailer: u32, nsegs: u32) -> Self {
        // Heuristic: MS controller always has ntrailer > 0 (v64+) or nsegs > 0.
        // Non-MS controllers have ntrailer == 0 and nsegs == 1. No byte that
        // names the kind of a non-MS controller is decoded, so those are Other.
        if ntrailer > 0 || nsegs > 1 {
            Self::Ms
        } else {
            Self::Other
        }
    }
}

/// Minimal metadata about one controller in a multi-controller RAW file.
#[derive(Debug, Clone)]
pub struct ControllerInfo {
    /// Zero-based controller index (position in `run_header_addrs`).
    pub index: usize,
    /// File offset to this controller's RunHeader.
    pub run_header_addr: u64,
    /// Whether this controller is the primary MS controller.
    pub is_ms_controller: bool,
    /// Inferred controller type.
    pub controller_type: ControllerType,
    /// First scan number.
    pub first_scan: u32,
    /// Last scan number.
    pub last_scan: u32,
    /// Acquisition start time (minutes).
    pub start_time: f64,
    /// Acquisition end time (minutes).
    pub end_time: f64,
}

// Validate known variable-length v66 event families against every preamble and
// the exact end of the trailer stream. Stream length alone is ambiguous: a
// 232/288-byte Lumos DIA stream can also fit the older 232/344-byte equation.
fn matches_v66_event_layout<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
    body_primary: usize,
    body_dependent: usize,
) -> Result<bool> {
    let start = r.position();
    let result = (|| {
        if stream_end > r.length()? {
            return Ok(false);
        }
        let mut signature = None;
        let mut preamble = [0u8; 136];
        for _ in 0..n_events {
            let position = r.position();
            if stream_end.saturating_sub(position) < preamble.len() as u64 {
                return Ok(false);
            }
            r.read_bytes_into(&mut preamble)?;
            // Use the stable prefix from this file, plus all documented enum
            // fields, to reject body bytes that merely resemble a scan level.
            let prefix = [preamble[0], preamble[1], preamble[2], preamble[3]];
            let expected = *signature.get_or_insert(prefix);
            if prefix != expected
                || crate::Polarity::from_byte(preamble[4]).is_none()
                || crate::ScanMode::from_byte(preamble[5]).is_none()
                || !(1..=8).contains(&preamble[6])
                || !matches!(
                    crate::ScanType::from_byte(preamble[7]),
                    Some(scan_type) if scan_type != crate::ScanType::Undefined
                )
                || preamble[10] > 1
                || crate::Ionization::from_byte(preamble[11]).is_none()
                || crate::Analyzer::from_byte(preamble[40]).is_none()
            {
                return Ok(false);
            }
            let body = if preamble[6] == 1 && preamble[10] == 0 {
                body_primary
            } else {
                body_dependent
            };
            if stream_end.saturating_sub(r.position()) < body as u64 {
                return Ok(false);
            }
            r.seek_to(r.position() + body as u64)?;
        }
        Ok(r.position() == stream_end)
    })();
    r.seek_to(start)?;
    result
}

fn known_v66_body_sizes<R: Read + Seek>(
    r: &mut BinaryReader<R>,
    n_events: u32,
    stream_end: u64,
) -> Result<Option<(usize, usize)>> {
    let stream_bytes = stream_end.saturating_sub(r.position());
    let n = u64::from(n_events);
    const PRIMARY_EVENT: u64 = 232;
    for dependent_event in [344u64, 288] {
        let Some(numerator) = n
            .checked_mul(dependent_event)
            .and_then(|total| total.checked_sub(stream_bytes))
        else {
            continue;
        };
        let gap = dependent_event - PRIMARY_EVENT;
        if numerator % gap != 0 {
            continue;
        }
        let n_primary = numerator / gap;
        // Uniform streams retain their existing size inference below.
        if n_primary == 0 || n_primary >= n {
            continue;
        }
        let body_primary = (PRIMARY_EVENT - 136) as usize;
        let body_dependent = (dependent_event - 136) as usize;
        if matches_v66_event_layout(r, n_events, stream_end, body_primary, body_dependent)? {
            return Ok(Some((body_primary, body_dependent)));
        }
    }
    Ok(None)
}

/// What a reader keeps of a file's two per-scan record streams.
///
/// Neither is kept by default, which is what [`RawFileReader::open`] and
/// [`RawFileReader::open_path`] do. A record stream is one
/// [`GenericRecord`] per scan, every field with its label: on a 136k-scan
/// Orbitrap acquisition the trailer stream alone is 8.6 million
/// `(String, GenericValue)` pairs, 10 million allocations and about 550 MiB
/// resident for as long as the file is open. Decoding spectra does not need
/// them: the values it reads are taken out while the file is opened and kept
/// in [`RawFileReader::scan_trailers`], 136 bytes a scan.
///
/// A caller that wants the records asks for them with
/// [`OpenOptions::with_records`] (or one of the two narrower builders). The
/// accessors do not quietly report an absent field when they were not kept:
/// [`RawFileReader::scan_params`] and [`RawFileReader::status_log_entry`]
/// return [`crate::Error::RecordsNotKept`].
///
/// ```no_run
/// # fn main() -> Result<(), sage_plus_raw::Error> {
/// use sage_plus_raw::{OpenOptions, RawFileReader};
///
/// // Spectra, their metadata and their filter strings: the default.
/// let lean = RawFileReader::open_path("example.raw")?;
/// assert!(lean.scan_params(1).is_err());
///
/// // Any trailer field of the schema, at the cost of the records.
/// let full = RawFileReader::open_path_with("example.raw", OpenOptions::with_records())?;
/// let params = full.scan_params(1)?;
/// # let _ = params;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenOptions {
    /// Keep every per-scan trailer record in
    /// [`RawFileReader::scan_parameters`], so [`RawFileReader::scan_params`]
    /// can hand out any field of the schema. Off, the default: that `Vec` is
    /// left empty, `scan_params` fails with
    /// [`crate::Error::RecordsNotKept`], and spectra, their metadata and
    /// their filter strings decode identically.
    pub keep_scan_parameters: bool,
    /// Keep every instrument status-log record in
    /// [`RawFileReader::inst_log`], for
    /// [`RawFileReader::status_log_entry`]. Off, the default: that `Vec` is
    /// left empty, `status_log_entry` fails with
    /// [`crate::Error::RecordsNotKept`], the records are not parsed, and
    /// nothing else changes - no decoding reads the status log. The log's
    /// header and the two addresses that bound its records are read either
    /// way, so [`RawFileReader::status_log_error`] reports a layout this
    /// reader does not understand whichever way the file was opened; a
    /// record that is itself malformed is only read, and only reported,
    /// when the records are kept. Neither ever fails the open, while a
    /// corrupt trailer record still does: the trailer stream is read for its
    /// values either way.
    pub keep_instrument_log: bool,
}

impl Default for OpenOptions {
    /// Keep only what decoding spectra needs: neither per-scan record
    /// stream, which is 550 MiB and 10 million allocations less for a
    /// 136k-scan Orbitrap file, with identical spectra, metadata and filter
    /// strings.
    fn default() -> Self {
        Self {
            keep_scan_parameters: false,
            keep_instrument_log: false,
        }
    }
}

impl OpenOptions {
    /// [`Self::default`]: neither per-scan record stream, named for what a
    /// caller that only decodes spectra is asking for.
    pub fn spectra_only() -> Self {
        Self::default()
    }

    /// Keep both per-scan record streams, for a caller that reads trailer or
    /// instrument-log fields beyond the ones decoding uses. This is what the
    /// reader did by default up to 0.1.2.
    pub fn with_records() -> Self {
        Self {
            keep_scan_parameters: true,
            keep_instrument_log: true,
        }
    }

    /// Keep the per-scan trailer records, for [`RawFileReader::scan_params`].
    pub fn with_scan_parameters(mut self) -> Self {
        self.keep_scan_parameters = true;
        self
    }

    /// Keep the per-scan instrument-log records, for
    /// [`RawFileReader::status_log_entry`].
    pub fn with_instrument_log(mut self) -> Self {
        self.keep_instrument_log = true;
        self
    }
}

impl RawFileReader {
    /// Open and parse a RAW file from a reader, keeping neither per-scan
    /// record stream ([`OpenOptions::default`]): spectra, their metadata and
    /// their filter strings, without the trailer and instrument-log records.
    /// [`Self::open_with`] keeps them.
    pub fn open<R: Read + Seek>(source: R) -> Result<Self> {
        Self::open_with(source, OpenOptions::default())
    }

    /// [`Self::open`] with [`OpenOptions`]: the same file, parsed the same
    /// way, keeping only the record streams the caller asks for.
    pub fn open_with<R: Read + Seek>(source: R, options: OpenOptions) -> Result<Self> {
        Self::open_inner(source, options)
            .map_err(|error| error.with_context(crate::ErrorContext::new(crate::Operation::Open)))
    }

    fn open_inner<R: Read + Seek>(source: R, options: OpenOptions) -> Result<Self> {
        let mut r = BinaryReader::new(source);

        // 1. FileHeader
        let header = FileHeader::read(&mut r)?;
        let version = header.version;

        // 2. SeqRow
        let seq_row = SeqRow::read(&mut r, version)?;

        // 3. ASInfo (read and discard preamble + string)
        let _as_preamble = r.read_bytes(24)?; // ASInfoPreamble: 24 bytes
        let _as_text = r.read_pascal_string()?;

        // 4. RawFileInfo
        let raw_file_info = RawFileInfo::read(&mut r, version)?;

        // 5. Extract addresses
        let data_addr = raw_file_info.preamble.data_addr;

        // 6. Select the MS controller RunHeader.
        // Multi-controller files (e.g. UV + MS) have one RunHeader per controller.
        // The MS controller has ntrailer > 0 (v64+) or first_scan <= last_scan with
        // nsegs > 0 (v63 and earlier). We iterate all addresses and pick the best.
        let (run_header, run_header_end) = {
            let addrs = &raw_file_info.preamble.run_header_addrs;
            let mut chosen = None;
            for &addr in addrs {
                if addr == 0 {
                    continue;
                }
                r.seek_to(addr)?;
                let rh = RunHeader::read(&mut r, version)?;
                // Heuristic for identifying the MS controller:
                // 1. For v64+: ntrailer > 0 (scan events present) - catches most instruments.
                // 2. For all versions: RunHeader.data_addr == preamble.data_addr - the MS
                //    controller's scan data begins at the same address the preamble declares.
                //    This catches TSQ/triple-quad instruments where ntrailer=0 (no scan events).
                // 3. Pre-v64 fallback: valid scan range with nsegs > 0.
                let is_ms = if version >= 64 {
                    rh.ntrailer > 0 || rh.data_addr == data_addr
                } else {
                    rh.sample_info.last_scan_number >= rh.sample_info.first_scan_number
                        && rh.nsegs > 0
                };
                if is_ms {
                    chosen = Some((rh, r.position()));
                    break;
                }
            }
            // Fall back to first address if no MS controller found
            match chosen {
                Some(found) => found,
                None => {
                    r.seek_to(addrs[0])?;
                    let rh = RunHeader::read(&mut r, version)?;
                    (rh, r.position())
                }
            }
        };

        let first_scan = run_header.sample_info.first_scan_number;
        let last_scan = run_header.sample_info.last_scan_number;
        let num_scans = compute_num_scans(first_scan, last_scan);

        // 7. Scan index
        r.seek_to(run_header.scan_index_addr)?;
        r.check_count(
            num_scans as u64,
            ScanIndexEntry::min_size_for_version(version),
        )?;
        let mut scan_index = Vec::with_capacity(num_scans as usize);
        for _ in 0..num_scans {
            scan_index.push(ScanIndexEntry::read(&mut r, version)?);
        }

        // 8. Scan event trailer
        r.seek_to(run_header.scan_trailer_addr)?;
        let n_events = if version >= 64 {
            // v64+: first u32 is a preamble (not count); use ntrailer from RunHeader
            let _preamble = r.read_u32()?;
            run_header.ntrailer
        } else {
            r.read_u32()?
        };
        let events_start = r.position();
        let stream_len = run_header
            .scan_params_addr
            .checked_sub(events_start)
            .filter(|&len| len > 0 && r.check_count(len, 1).is_ok());
        let decoded = match stream_len {
            Some(len) => {
                let stream = r.read_bytes(len as usize)?;
                crate::event_stream::decode(&stream, version, n_events)
            }
            None => None,
        };
        let scan_events = if let Some(events) = decoded {
            events
        } else {
            // Legacy fixed-size heuristics, kept for streams the
            // self-describing decoder cannot account for byte for byte.
            r.seek_to(events_start)?;
            // For v66, compute per-event body sizes from the stream's address range.
            // The scan event stream spans [scan_trailer_addr+4 .. scan_params_addr).
            // Each event = preamble (136 bytes) + body.
            //
            // Simple instruments (Q Exactive, Exploris): all events are identical in
            // size so stream_bytes divides evenly by n_events.
            //
            // Tribrid instruments (Eclipse, Fusion Lumos): primary (MS1) scans and
            // dependent (MS2+) scans have different body layouts:
            //   Primary event:   232 bytes total (preamble 136 + body 96)
            //   Dependent event: 288 or 344 bytes total (body 152 or 208)
            // Lumos DIA (PXD031322) uses 232/288; Eclipse EThcD and other Lumos
            // workflows use 232/344. Check boundaries before the historical inference.
            let preamble_size = ScanEventPreamble::size_for_version(version);
            let (v66_body_primary, v66_body_dependent): (usize, usize) = if version >= 66
                && n_events > 0
            {
                let stream_bytes = run_header
                    .scan_params_addr
                    .saturating_sub(run_header.scan_trailer_addr)
                    .saturating_sub(4);
                let remainder = stream_bytes % n_events as u64;
                if let Some(sizes) =
                    known_v66_body_sizes(&mut r, n_events, run_header.scan_params_addr)?
                {
                    sizes
                } else if remainder == 0 {
                    // Uniform event size (Q Exactive, Exploris, etc.)
                    let body = (stream_bytes / n_events as u64) as usize;
                    let body = body.saturating_sub(preamble_size);
                    (body, body)
                } else {
                    // Variable-length events: tribrid Orbitrap instruments.
                    // Known sizes: primary=232, dependent=344 (body 96 and 208).
                    const PRIMARY_EVENT: u64 = 232;
                    const DEPENDENT_EVENT: u64 = 344;
                    let gap = DEPENDENT_EVENT - PRIMARY_EVENT;
                    let n = n_events as u64;
                    // n_primary * PRIMARY_EVENT + n_dependent * DEPENDENT_EVENT = stream_bytes
                    // n_primary + n_dependent = n
                    // => n_primary = (n * DEPENDENT_EVENT - stream_bytes) / gap
                    let n_primary_numerator = n
                        .saturating_mul(DEPENDENT_EVENT)
                        .saturating_sub(stream_bytes);
                    if n_primary_numerator % gap == 0 {
                        let n_primary = n_primary_numerator / gap;
                        let n_dependent = n.saturating_sub(n_primary);
                        let total_check = n_primary * PRIMARY_EVENT + n_dependent * DEPENDENT_EVENT;
                        if total_check == stream_bytes {
                            // Verified: use the tribrid sizes.
                            (
                                (PRIMARY_EVENT as usize).saturating_sub(preamble_size),
                                (DEPENDENT_EVENT as usize).saturating_sub(preamble_size),
                            )
                        } else {
                            let body = ((stream_bytes / n) as usize).saturating_sub(preamble_size);
                            (body, body)
                        }
                    } else {
                        let body = ((stream_bytes / n) as usize).saturating_sub(preamble_size);
                        (body, body)
                    }
                }
            } else {
                (0, 0)
            };
            // Each event consumes at least its preamble on disk (the body may add
            // more, but the preamble alone is a safe lower bound for the count check).
            r.check_count(n_events as u64, preamble_size as u64)?;
            let mut scan_events = Vec::with_capacity(n_events as usize);
            for _ in 0..n_events {
                scan_events.push(ScanEvent::read(
                    &mut r,
                    version,
                    v66_body_primary,
                    v66_body_dependent,
                )?);
            }

            scan_events
        };

        // 9. Error log
        let n_errors = run_header.sample_info.error_log_length;
        let error_log = if n_errors > 0 {
            r.seek_to(run_header.error_log_addr)?;
            if version >= 64 {
                let _preamble = r.read_u32()?;
            }
            // Minimum on-disk size of one entry: f32 time (4) + u32 pascal
            // string char count (4), i.e. an empty message.
            r.check_count(n_errors as u64, 8)?;
            let mut log = Vec::with_capacity(n_errors as usize);
            for _ in 0..n_errors {
                log.push(ErrorEntry::read(&mut r)?);
            }
            log
        } else {
            // Ensure reader is positioned at error_log_addr even when empty.
            r.seek_to(run_header.error_log_addr)?;
            Vec::new()
        };
        // The GDH for scan parameters immediately follows the error-log entries.
        // Do NOT seek back to error_log_addr - doing so would cause find_forward
        // to scan over the scan_index (which may sit between error_log and
        // scan_trailer in some file layouts), creating a CPU-spinning O(n) search
        // through megabytes of binary scan data.
        let after_error_log = r.position();

        // 10. Scan parameters (trailer extra) - GenericData format in v64+.
        //     The schema (GDH) is written just after the error-log entries;
        //     the records are written at `scan_params_addr` (tail of file)
        //     with NO stream preamble - records begin directly at
        //     scan_params_addr. Any bytes after the last record are trailing
        //     padding and can be ignored.
        let (scan_parameters_header, scan_parameters, scan_trailers) = if version >= 64 {
            // Search from after the error log entries up to scan_trailer.
            // This skips any scan_index data that may sit in between.
            let scan_distance = run_header.scan_trailer_addr.saturating_sub(after_error_log);
            // Estimate per-record size from the tail of the file using integer
            // division. Any remainder bytes are trailing data, not a preamble.
            let file_size = r.length()?;
            let tail = file_size.saturating_sub(run_header.scan_params_addr);
            let expected_record_size = if num_scans > 0 && tail > 0 {
                let per_scan = tail / num_scans as u64;
                if per_scan >= 4 {
                    Some(per_scan as usize)
                } else {
                    None
                }
            } else {
                None
            };
            match GenericDataHeader::find_forward(&mut r, scan_distance, expected_record_size)? {
                Some(hdr) => {
                    // Records start directly at scan_params_addr - no stream preamble.
                    r.seek_to(run_header.scan_params_addr)?;
                    r.check_count(num_scans as u64, hdr.fixed_record_size().max(1) as u64)?;
                    // Every scan's trailer values are taken out here, so
                    // decoding never consults the records themselves and a
                    // caller that does not want them pays neither the
                    // memory nor the allocations.
                    let mut params = Vec::with_capacity(if options.keep_scan_parameters {
                        num_scans as usize
                    } else {
                        0
                    });
                    let mut trailers = Vec::with_capacity(num_scans as usize);
                    let mut reused = GenericRecord { values: Vec::new() };
                    let mut scratch = Vec::new();
                    for _ in 0..num_scans {
                        if options.keep_scan_parameters {
                            let record = GenericRecord::read(&mut r, &hdr)?;
                            trailers.push(ScanTrailer::from_params(&ScanParams(&record)));
                            params.push(record);
                        } else {
                            reused.read_into(&mut r, &hdr, &mut scratch)?;
                            trailers.push(ScanTrailer::from_params(&ScanParams(&reused)));
                        }
                    }
                    (hdr, params, trailers)
                }
                None => (
                    GenericDataHeader { fields: Vec::new() },
                    Vec::new(),
                    Vec::new(),
                ),
            }
        } else {
            (
                GenericDataHeader { fields: Vec::new() },
                Vec::new(),
                Vec::new(),
            )
        };

        // 11. Instrument status log. A failure does not fail the open, but
        //     it is recorded in `status_log_error`, never left as an empty
        //     log that looks valid.
        let (inst_log_header, inst_log, status_log_error) = if version >= 57 {
            match read_status_log(
                &mut r,
                run_header_end,
                run_header.inst_log_addr,
                run_header.sample_info.inst_log_length,
                run_header.error_log_addr,
                options.keep_instrument_log,
            ) {
                Ok((hdr, log)) => (hdr, log, None),
                Err(e) => (
                    GenericDataHeader { fields: Vec::new() },
                    Vec::new(),
                    Some(e),
                ),
            }
        } else {
            (
                GenericDataHeader { fields: Vec::new() },
                Vec::new(),
                Some(format!(
                    "status-log decoding is not supported for file version {version}"
                )),
            )
        };
        let inst_log_time_axis = status_log_time_axis(&inst_log);

        // Detect flat-peak (TSQ/SRM) format.
        // Reliable indicator: ntrailer == 0 means no scan event trailer was written, which
        // is the case for all TSQ/triple-quad SRM instruments.
        // Fallback: first scan data_size < 100 (catches edge cases with tiny SRM windows).
        // In the flat format, data_size is the number of MRM peaks, not bytes.
        let flat_peaks = run_header.ntrailer == 0
            || scan_index
                .first()
                .map(|e| e.data_size < 100)
                .unwrap_or(false);

        // Classify scan format and device family.
        let scan_format = crate::scan_format::ScanDataFormat::detect(version, flat_peaks);
        let first_analyzer = scan_events.first().and_then(|e| e.preamble.analyzer());

        // For SRM (flat-peak) files, read the entire pre-scan-data region so that
        // we can extract Q1 values from the method/transition table stored there.
        // For other instruments, read only 64 KB for instrument model detection.
        let scan_window_cap = if flat_peaks { data_addr } else { 64 * 1024u64 };
        let window_len = scan_window_cap.min(data_addr);
        let metadata_window = if window_len > 0 {
            r.seek_to(0)?;
            r.read_bytes(window_len as usize).unwrap_or_default()
        } else {
            Vec::new()
        };
        // Only needed when the metadata window names no model (#59); a failed
        // read just leaves the model undetected, as before.
        // Layout confirmed on v57, v64, and v66 files.
        let inst_id_models = if version >= 57 {
            read_inst_id_models(&mut r, run_header_end).unwrap_or_default()
        } else {
            Vec::new()
        };
        // All BinaryReader operations are complete; reclaim the underlying source so
        // it can be used for on-demand reads (e.g. Q3 window table from scan records).
        let file_len = r.length()?;
        let mut source = r.into_inner();
        let detected = crate::device::DeviceFamily::detect_instrument(
            &metadata_window,
            &header.audit_start.tag2,
            &seq_row.inst_method,
            first_analyzer,
        );
        let detected = match detected.model {
            Some(_) => detected,
            None => crate::device::DeviceFamily::detect_from_model_strings(&inst_id_models)
                .unwrap_or(detected),
        };
        let device_family = detected.family;
        let instrument_model = detected.model;

        // For SRM files: extract Q1 masses, Q3 window pairs, and (for v63) collision energies
        // from the pre-scan-data header region and/or the scan data records.
        //
        // v66 (TSQ Quantiva / TSQ Altis, FlatV66):
        //   Transition table layout: [Q1: f64][Q3_lo: f64][Q3_hi: f64] per channel.
        //   Anchor: scan_index.high_mz equals the Q3_hi of the highest-Q3 channel for each
        //   event class.  Q3 window pairs come from the per-scan record header.
        //
        // v63 (TSQ Quantum / TSQ Vantage, FlatV63):
        //   Transition table layout: 72-byte records; Q1 at [+16], Q3_center at [+24],
        //   Q3_width at [+32], CE at [+48].  scan_index.low_mz/high_mz hold the instrument
        //   scan range (not per-transition values), so the high_mz anchor does not apply.
        //   Q3 centers come from the first scan's peak list; Q3 windows are computed as
        //   Q3_center ± Q3_width/2.
        let (srm_q1_by_event, srm_q3_windows, srm_ce_by_event) = {
            use crate::scan_format::ScanDataFormat;
            match (flat_peaks, scan_format) {
                (true, ScanDataFormat::FlatV66) if metadata_window.len() >= 24 => {
                    // --- v66 Q1 extraction: anchor on scan_index.high_mz ---
                    let mut event_q3_hi: HashMap<u16, f64> = HashMap::new();
                    for entry in &scan_index {
                        if entry.high_mz > 50.0 && entry.high_mz < 2000.0 {
                            event_q3_hi.entry(entry.scan_event).or_insert(entry.high_mz);
                        }
                    }
                    let data = &metadata_window;
                    let mut q1_map: HashMap<u16, f64> = HashMap::new();
                    'outer_v66: for (&event, &q3_hi_target) in &event_q3_hi {
                        let end = data.len().saturating_sub(8);
                        for i in 16..end {
                            let hi = crate::bytes::read_f64_le(data, i)?;
                            if (hi - q3_hi_target).abs() < 0.002 {
                                let lo = crate::bytes::read_f64_le(data, i - 8)?;
                                if hi > lo && (hi - lo) < 0.1 {
                                    let q1 = crate::bytes::read_f64_le(data, i - 16)?;
                                    if q1 > 50.0 && q1 < 3000.0 {
                                        q1_map.insert(event, q1);
                                        continue 'outer_v66;
                                    }
                                }
                            }
                        }
                    }
                    // --- v66 Q3 window extraction: read per-scan record header ---
                    let mut seen: HashMap<u16, bool> = HashMap::new();
                    let mut q3_map: HashMap<u16, Vec<(f32, f32)>> = HashMap::new();
                    for entry in &scan_index {
                        if seen.contains_key(&entry.scan_event) {
                            continue;
                        }
                        seen.insert(entry.scan_event, true);
                        if let Ok(windows) = crate::scan_data::read_scan_srm_v66_windows(
                            &mut source,
                            data_addr,
                            entry.offset,
                        ) {
                            if !windows.is_empty() {
                                q3_map.insert(entry.scan_event, windows);
                            }
                        }
                    }
                    (q1_map, q3_map, HashMap::new())
                }
                (true, ScanDataFormat::FlatV63) => {
                    // --- v63 Q1 + Q3 window + CE extraction ---
                    // Read peaks from the first scan of each event class; each peak's mz
                    // is the Q3 center for that channel.  Search the pre-data region for
                    // the Q3_center value to find Q1, Q3_width, and CE from the transition
                    // table.  Q3 windows are computed as (Q3_center - width/2, Q3_center + width/2).
                    let mut seen: HashMap<u16, bool> = HashMap::new();
                    let mut q1_map: HashMap<u16, f64> = HashMap::new();
                    let mut q3_map: HashMap<u16, Vec<(f32, f32)>> = HashMap::new();
                    let mut ce_map: HashMap<u16, f64> = HashMap::new();
                    let data = &metadata_window;
                    for entry in &scan_index {
                        let ev = entry.scan_event;
                        if seen.contains_key(&ev) {
                            continue;
                        }
                        seen.insert(ev, true);
                        let peaks = match read_flat_peaks(
                            &mut source,
                            data_addr,
                            entry.offset,
                            entry.data_size,
                        ) {
                            Ok(p) if !p.is_empty() => p,
                            _ => continue,
                        };
                        // Use the first peak's mz as Q3_center anchor.
                        if let Some((q1, q3w, ce)) = search_v63_transition(data, peaks[0].mz) {
                            q1_map.insert(ev, q1);
                            ce_map.insert(ev, ce);
                            let half = (q3w / 2.0) as f32;
                            let windows: Vec<(f32, f32)> = peaks
                                .iter()
                                .map(|p| (p.mz as f32 - half, p.mz as f32 + half))
                                .collect();
                            q3_map.insert(ev, windows);
                        }
                    }
                    (q1_map, q3_map, ce_map)
                }
                _ => (HashMap::new(), HashMap::new(), HashMap::new()),
            }
        };

        let mut reader = Self {
            header,
            seq_row,
            raw_file_info,
            run_header,
            scan_index,
            scan_events,
            scan_parameters_header,
            scan_parameters,
            scan_trailers,
            error_log,
            inst_log_header,
            inst_log,
            inst_log_time_axis,
            status_log_error,
            options,
            version,
            num_scans,
            file_len,
            data_addr,
            flat_peaks,
            scan_format,
            device_family,
            instrument_model,
            srm_q1_by_event,
            srm_q3_windows,
            srm_ce_by_event,
            source_cid_by_method_event: Default::default(),
        };
        if let Some(text) = reader
            .method_window(&mut source)
            .and_then(|window| method_settings_text(&window))
        {
            reader.source_cid_by_method_event =
                crate::instrument_method::source_cid_settings(&text);
        }
        Ok(reader)
    }

    /// Open a RAW file from a path, keeping neither per-scan record stream
    /// ([`OpenOptions::default`]). [`Self::open_path_with`] keeps them.
    pub fn open_path(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::open_path_with(path, OpenOptions::default())
    }

    /// [`Self::open_path`] with [`OpenOptions`].
    pub fn open_path_with(path: impl AsRef<std::path::Path>, options: OpenOptions) -> Result<Self> {
        let path = path.as_ref();
        let result = (|| {
            let file = std::fs::File::open(path)?;
            Self::open_with(std::io::BufReader::new(file), options)
        })();
        result.map_err(|error: Error| {
            let mut context = crate::ErrorContext::new(crate::Operation::Open);
            context.path = Some(path.to_path_buf());
            error.with_context(context)
        })
    }

    /// Enumerate all controllers in this RAW file.
    ///
    /// Multi-detector acquisition systems write one [`RunHeader`] per
    /// controller (MS, UV, PDA, Analog). This method parses all controller
    /// headers and returns a `Vec<ControllerInfo>` with basic metadata for
    /// each. The primary MS controller can be identified via
    /// [`ControllerInfo::is_ms_controller`].
    ///
    /// For single-controller files (the common case), this returns a
    /// one-element vec with the MS controller.
    pub fn controllers<R: Read + Seek>(&self, source: &mut R) -> Result<Vec<ControllerInfo>> {
        let mut r = BinaryReader::new(source);
        let addrs = &self.raw_file_info.preamble.run_header_addrs;
        let mut infos = Vec::with_capacity(addrs.len());
        for (i, &addr) in addrs.iter().enumerate() {
            if addr == 0 {
                continue;
            }
            r.seek_to(addr)?;
            let rh = RunHeader::read(&mut r, self.version)?;
            let is_ms = if self.version >= 64 {
                rh.ntrailer > 0 || rh.data_addr == self.data_addr
            } else {
                rh.nsegs > 0
            };
            let ct = if is_ms {
                ControllerType::Ms
            } else {
                ControllerType::from_nsegs_ntrailer(rh.ntrailer, rh.nsegs)
            };
            infos.push(ControllerInfo {
                index: i,
                run_header_addr: addr,
                is_ms_controller: is_ms,
                controller_type: ct,
                first_scan: rh.sample_info.first_scan_number,
                last_scan: rh.sample_info.last_scan_number,
                start_time: rh.sample_info.start_time,
                end_time: rh.sample_info.end_time,
            });
        }
        Ok(infos)
    }

    /// Look up the [`ScanIndexEntry`] for a 1-based scan number, bounds- and
    /// underflow-checked.
    ///
    /// `scan_number` is caller-provided (and, via the public API, ultimately
    /// file/user controlled) and `first_scan_number` is itself an untrusted
    /// value read from the file, so a plain `scan_number - first_scan_number`
    /// subtraction can underflow when `scan_number` is smaller - not just an
    /// "index too large" situation. Both cases are simply out of range.
    fn scan_index_entry(&self, scan_number: u32) -> Result<&ScanIndexEntry> {
        let idx = scan_number_to_index(scan_number, self.run_header.sample_info.first_scan_number)
            .ok_or(Error::InvalidScanNumber(scan_number))?;
        self.scan_index
            .get(idx)
            .ok_or(Error::InvalidScanNumber(scan_number))
    }

    pub(crate) fn scan_context(
        &self,
        scan_number: u32,
        operation: crate::Operation,
    ) -> crate::ErrorContext {
        let scan_index = scan_number.checked_sub(self.run_header.sample_info.first_scan_number);
        let byte_offset = self.scan_index_entry(scan_number).ok().and_then(|entry| {
            let offset = self.data_addr.checked_add(entry.offset)?;
            if self.scan_format == crate::ScanDataFormat::FlatV63 {
                offset.checked_sub(u64::from(entry.data_size))
            } else {
                Some(offset)
            }
        });
        crate::ErrorContext {
            operation,
            path: None,
            scan_index,
            scan_number: Some(scan_number),
            byte_offset,
        }
    }

    /// Read a single scan data packet (PacketHeader format).
    pub fn read_scan<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<ScanDataPacket> {
        self.read_scan_with(source, scan_number, &mut Vec::new())
    }

    /// [`Self::read_scan`] with a byte buffer the caller keeps between
    /// scans, so reading a file front to back does not allocate one per
    /// scan. The buffer's contents are not meaningful afterwards.
    pub(crate) fn read_scan_with<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
        scratch: &mut Vec<u8>,
    ) -> Result<ScanDataPacket> {
        self.read_scan_inner(source, scan_number, scratch)
            .map_err(|error| {
                error.with_context(self.scan_context(scan_number, crate::Operation::ReadScan))
            })
    }

    fn read_scan_inner<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
        scratch: &mut Vec<u8>,
    ) -> Result<ScanDataPacket> {
        let entry = self.scan_index_entry(scan_number)?;
        // Both are untrusted u64 values read from the file (a
        // RawFileInfo address and a ScanIndexEntry offset); saturate
        // instead of panicking on overflow for a corrupt combination.
        let abs_offset = self.data_addr.saturating_add(entry.offset);
        source.seek(SeekFrom::Start(abs_offset))?;
        let mut r = BinaryReader::at(source, abs_offset, self.file_len);
        ScanDataPacket::read(&mut r, scratch)
    }

    /// Read a single scan packet's centroid peaks and FT label data
    /// (resolution / noise / baseline), skipping the profile signal for speed.
    ///
    /// Only valid for PacketHeader-format files; TSQ/SRM scans carry no FT
    /// label data.
    pub fn read_scan_labels<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<ScanDataPacket> {
        self.read_scan_labels_inner(source, scan_number, &mut Vec::new())
            .map_err(|error| {
                error.with_context(self.scan_context(scan_number, crate::Operation::ReadScan))
            })
    }

    fn read_scan_labels_inner<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
        scratch: &mut Vec<u8>,
    ) -> Result<ScanDataPacket> {
        use crate::scan_format::ScanDataFormat;
        if self.scan_format != ScanDataFormat::PacketHeader {
            return Err(Error::UnsupportedOperation(
                "centroid_labels / read_scan_labels requires a PacketHeader file (Orbitrap/ion-trap); TSQ/SRM files carry no FT label data",
            ));
        }
        let entry = self.scan_index_entry(scan_number)?;
        // Both are untrusted u64 values read from the file (a
        // RawFileInfo address and a ScanIndexEntry offset); saturate
        // instead of panicking on overflow for a corrupt combination.
        let abs_offset = self.data_addr.saturating_add(entry.offset);
        source.seek(SeekFrom::Start(abs_offset))?;
        let mut r = BinaryReader::at(source, abs_offset, self.file_len);
        ScanDataPacket::read_skip_profile(&mut r, scratch)
    }

    /// Read a single scan as flat peaks (TSQ/SRM format).
    ///
    /// In this format, `entry.offset` is the cumulative end byte offset within
    /// the data stream. Peaks are (f32, f32) pairs at the end of each record.
    pub fn read_scan_flat<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        self.read_scan_flat_inner(source, scan_number)
            .map_err(|error| {
                error.with_context(self.scan_context(scan_number, crate::Operation::ReadScan))
            })
    }

    fn read_scan_flat_inner<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        let entry = self.scan_index_entry(scan_number)?;
        read_flat_peaks(source, self.data_addr, entry.offset, entry.data_size)
    }

    /// Read a single scan in v66 SRM format (TSQ Quantiva / TSQ Altis).
    ///
    /// `entry.offset` is the START byte offset within the data stream.
    /// The record is fixed-size (`entry.data_size` bytes) and contains:
    ///   n_peaks (u32), header, m/z window table, then peak triplets.
    pub fn read_scan_srm_v66<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        self.read_scan_srm_v66_inner(source, scan_number)
            .map_err(|error| {
                error.with_context(self.scan_context(scan_number, crate::Operation::ReadScan))
            })
    }

    fn read_scan_srm_v66_inner<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        let entry = self.scan_index_entry(scan_number)?;
        read_scan_srm_v66(source, self.data_addr, entry.offset, entry.data_size)
    }

    /// Read a single scan's peaks using whichever decoder matches this file's
    /// scan-data format.
    ///
    /// This low-level entry point dispatches on
    /// [`Self::scan_format`] so callers do not have to know whether a file is
    /// a TSQ SRM run (flat peaks) or an Orbitrap/ion-trap acquisition
    /// (PacketHeader records). Prefer [`crate::try_extract_spectrum_arrays`]
    /// for validated scientific arrays and contextual metadata.
    ///
    /// The returned `Vec<Peak>` contains centroided peaks regardless of the
    /// underlying format. For PacketHeader files that also contain a profile
    /// signal, use [`Self::read_scan`] to access both.
    pub fn read_scan_peaks<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        use crate::scan_format::ScanDataFormat;
        match self.scan_format {
            ScanDataFormat::PacketHeader => {
                let pkt = self.read_scan(source, scan_number)?;
                Ok(pkt.peaks)
            }
            ScanDataFormat::FlatV63 => self.read_scan_flat(source, scan_number),
            ScanDataFormat::FlatV66 => self.read_scan_srm_v66(source, scan_number),
        }
    }

    /// Read centroided peaks only, skipping profile data.
    ///
    /// For PacketHeader files (Orbitrap / ion-trap), this skips the large
    /// profile-data section, making it 2-10× faster than
    /// [`Self::read_scan_peaks`] when only centroided m/z and intensity values
    /// are needed (e.g. mzML export, peak area queries).
    ///
    /// For TSQ/SRM files this is identical to [`Self::read_scan_peaks`].
    pub fn read_peaks_only<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
    ) -> Result<Vec<Peak>> {
        self.read_peaks_only_with(source, scan_number, &mut Vec::new())
    }

    /// [`Self::read_peaks_only`] with a byte buffer the caller keeps between
    /// scans, so reading a file front to back does not allocate one per
    /// scan. The buffer's contents are not meaningful afterwards.
    pub(crate) fn read_peaks_only_with<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
        scratch: &mut Vec<u8>,
    ) -> Result<Vec<Peak>> {
        self.read_peaks_only_inner(source, scan_number, scratch)
            .map_err(|error| {
                error.with_context(self.scan_context(scan_number, crate::Operation::ReadScan))
            })
    }

    /// [`Self::read_peaks_only_with`] as the undecoded peak-list block, for
    /// a caller that fills its own m/z and intensity arrays from it
    /// (`scan_data::for_each_peak`) instead of taking a `Vec<Peak>` it would
    /// only copy out of. Returns the block and whether its m/z fields are
    /// f64.
    ///
    /// PacketHeader files only: a TSQ/SRM record has no peak-list block, so
    /// those formats go through [`Self::read_peaks_only_with`].
    pub(crate) fn read_peaks_only_block_with<'a, R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
        scratch: &'a mut Vec<u8>,
    ) -> Result<(&'a [u8], bool)> {
        self.read_peaks_only_block_inner(source, scan_number, scratch)
            .map_err(|error| {
                error.with_context(self.scan_context(scan_number, crate::Operation::ReadScan))
            })
    }

    fn read_peaks_only_block_inner<'a, R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
        scratch: &'a mut Vec<u8>,
    ) -> Result<(&'a [u8], bool)> {
        use crate::scan_format::ScanDataFormat;
        if self.scan_format != ScanDataFormat::PacketHeader {
            return Err(Error::UnsupportedOperation(
                "peak-list blocks require a PacketHeader file (Orbitrap/ion-trap); TSQ/SRM records carry no peak list",
            ));
        }
        let entry = self.scan_index_entry(scan_number)?;
        // Both are untrusted u64 values read from the file (a
        // RawFileInfo address and a ScanIndexEntry offset); saturate
        // instead of panicking on overflow for a corrupt combination.
        let abs_offset = self.data_addr.saturating_add(entry.offset);
        source.seek(SeekFrom::Start(abs_offset))?;
        let mut r = BinaryReader::at(source, abs_offset, self.file_len);
        ScanDataPacket::read_peaks_only_block(&mut r, scratch)
    }

    fn read_peaks_only_inner<R: Read + Seek>(
        &self,
        source: &mut R,
        scan_number: u32,
        scratch: &mut Vec<u8>,
    ) -> Result<Vec<Peak>> {
        use crate::scan_format::ScanDataFormat;
        match self.scan_format {
            ScanDataFormat::PacketHeader => {
                let entry = self.scan_index_entry(scan_number)?;
                // Both are untrusted u64 values read from the file (a
                // RawFileInfo address and a ScanIndexEntry offset); saturate
                // instead of panicking on overflow for a corrupt combination.
                let abs_offset = self.data_addr.saturating_add(entry.offset);
                source.seek(SeekFrom::Start(abs_offset))?;
                let mut r = BinaryReader::at(source, abs_offset, self.file_len);
                ScanDataPacket::read_peaks_only(&mut r, scratch)
            }
            ScanDataFormat::FlatV63 => self.read_scan_flat(source, scan_number),
            ScanDataFormat::FlatV66 => self.read_scan_srm_v66(source, scan_number),
        }
    }

    /// What this reader was asked to keep when the file was opened.
    pub fn open_options(&self) -> OpenOptions {
        self.options
    }

    /// Return the scan-parameter record for a given 1-based scan number.
    ///
    /// # Errors
    ///
    /// [`crate::Error::RecordsNotKept`] when the records were not kept
    /// ([`OpenOptions::keep_scan_parameters`], off by default), so a caller
    /// cannot read "no such field" into a record that was never read.
    /// [`crate::Error::InvalidScanNumber`] when the file has no
    /// scan-parameter stream, or `scan_number` is outside the valid range.
    pub fn scan_parameters(&self, scan_number: u32) -> Result<&GenericRecord> {
        if !self.options.keep_scan_parameters {
            return Err(Error::RecordsNotKept("scan parameter"));
        }
        let first = self.run_header.sample_info.first_scan_number;
        scan_number
            .checked_sub(first)
            .and_then(|idx| self.scan_parameters.get(idx as usize))
            .ok_or(Error::InvalidScanNumber(scan_number))
    }

    /// Return a typed view of the scan-parameter record for a given scan.
    ///
    /// This wraps [`Self::scan_parameters`] in a [`ScanParams`] accessor that
    /// provides named, type-safe fields and handles label-name variations
    /// across instrument families.
    ///
    /// # Errors
    ///
    /// As [`Self::scan_parameters`]. The ten values decoding a spectrum reads
    /// are in [`Self::scan_trailer`] whether or not the records were kept.
    pub fn scan_params(&self, scan_number: u32) -> Result<ScanParams<'_>> {
        self.scan_parameters(scan_number).map(ScanParams)
    }

    /// The trailer values decoding this scan reads, from
    /// [`Self::scan_trailers`].
    ///
    /// Unlike [`Self::scan_params`] this is there whether or not the records
    /// were kept ([`OpenOptions::keep_scan_parameters`], off by default),
    /// which is why it needs no option and cannot fail that way. It is what
    /// [`crate::scan_metadata`] and the rendered scan filter read. `None`
    /// when the file has no trailer stream or the scan is out of range.
    pub fn scan_trailer(&self, scan_number: u32) -> Option<&ScanTrailer> {
        let first = self.run_header.sample_info.first_scan_number;
        let idx = scan_number.checked_sub(first)? as usize;
        self.scan_trailers.get(idx)
    }

    /// The status-log record in effect when `scan_number` was acquired: the
    /// last record on the acquisition's time axis
    /// ([`Self::inst_log_time_axis`]) whose time is at or before the scan's
    /// start time.
    ///
    /// The status log is a time series, not one record per scan, so a scan
    /// acquired before the first record has none (upstream OpenTFRaw
    /// e5f4aff).
    ///
    /// # Errors
    ///
    /// [`crate::Error::RecordsNotKept`] when the records were not kept
    /// ([`OpenOptions::keep_instrument_log`], off by default): the stream is
    /// then not parsed. [`crate::Error::StatusLogNotDecoded`] when the log's
    /// layout was not understood ([`Self::status_log_error`]).
    /// [`crate::Error::InvalidScanNumber`] when the scan is out of range, or
    /// no record was written at or before it.
    pub fn status_log_record(&self, scan_number: u32) -> Result<&StatusLogRecord> {
        if !self.options.keep_instrument_log {
            return Err(Error::RecordsNotKept("instrument log"));
        }
        if let Some(error) = &self.status_log_error {
            return Err(Error::StatusLogNotDecoded(error.clone()));
        }
        let first = self.run_header.sample_info.first_scan_number;
        let record = scan_number.checked_sub(first).and_then(|idx| {
            let rt = self.scan_index.get(idx as usize)?.start_time;
            status_log_at(self.inst_log.get(self.inst_log_time_axis.clone())?, rt)
        });
        record.ok_or(Error::InvalidScanNumber(scan_number))
    }

    /// The values of [`Self::status_log_record`] for `scan_number`.
    ///
    /// The instrument status log holds instrument-state values
    /// (temperatures, voltages, pressures, etc.) written over time, not one
    /// record per scan.
    ///
    /// # Errors
    ///
    /// As [`Self::status_log_record`].
    pub fn inst_log_record(&self, scan_number: u32) -> Result<&GenericRecord> {
        self.status_log_record(scan_number).map(|rec| &rec.record)
    }

    /// Why the status log could not be decoded, or `None` when it was.
    pub fn status_log_error(&self) -> Option<&str> {
        self.status_log_error.as_deref()
    }

    /// Return a typed [`StatusLogEntry`] view for the given scan number.
    ///
    /// This wraps [`Self::inst_log_record`] and provides named, type-safe
    /// accessors for common instrument-status fields.
    ///
    /// # Errors
    ///
    /// As [`Self::status_log_record`].
    pub fn status_log_entry(&self, scan_number: u32) -> Result<StatusLogEntry<'_>> {
        self.inst_log_record(scan_number).map(StatusLogEntry)
    }

    /// Return a reconstructed Thermo scan filter subset for a given scan
    /// (1-based scan number), or `None` if the scan is out of range.
    ///
    /// Example output: `"FTMS + p NSI Full ms [350.0000-1500.0000]"`.
    ///
    /// Activation clauses are included only for qualified v66 reaction tags.
    /// See [`crate::scan_filter`] for grammar details.
    pub fn scan_filter(&self, scan_number: u32) -> Option<String> {
        let mut out = String::with_capacity(96);
        self.scan_filter_into(scan_number, &mut out).then_some(out)
    }

    /// Render [`Self::scan_filter`] into `out`, reusing its allocation
    /// instead of returning a new `String`, for a caller walking many scans.
    ///
    /// `out` is cleared first. Returns false, leaving `out` empty, when the
    /// scan is out of range or an SRM scan has no stored windows; otherwise
    /// the bytes written are exactly what [`Self::scan_filter`] returns.
    pub fn scan_filter_into(&self, scan_number: u32, out: &mut String) -> bool {
        out.clear();
        if self.render_scan_filter(scan_number, out).is_none() {
            out.clear();
            return false;
        }
        true
    }

    fn render_scan_filter(&self, scan_number: u32, out: &mut String) -> Option<()> {
        use std::fmt::Write as _;
        let first = self.run_header.sample_info.first_scan_number;
        let idx = scan_number.checked_sub(first)? as usize;
        let entry = self.scan_index.get(idx)?;

        // SRM files have no scan events; build the filter string from
        // the pre-loaded Q1 and Q3 window maps.
        if self.flat_peaks {
            let q1 = self.srm_q1_by_event.get(&entry.scan_event).copied()?;
            let windows = self.srm_q3_windows.get(&entry.scan_event)?;
            // No ionization token: these files have no scan event, so the
            // ionization byte is not available, which is what the renderer
            // does for an unknown ionization anywhere else. The fixed NSI
            // (v63) and ESI (v66) tokens this wrote are not in the file, and
            // the embedded methods of PXD056439 (NSI) and PXD041995 (H-ESI)
            // contradict them (upstream OpenTFRaw b2418f2). The transition's
            // collision energy stays out of the filter string; it reaches a
            // caller through the decoded precursor instead
            // (`RawFileReader::srm_ce_by_event`).
            // Writing into a String cannot fail; the Result is discarded
            // rather than unwrapped.
            let _ = write!(out, "c SRM ms2 {q1:.3}");
            if !windows.is_empty() {
                out.push(' ');
                out.push('[');
                for (i, (lo, hi)) in windows.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{lo:.3}-{hi:.3}");
                }
                out.push(']');
            }
            return Some(());
        }

        let event = self.scan_events.get(idx)?;
        // Precursor m/z and activation energy come from the per-scan params
        // table (not the event body) for v66+. Fall back silently if missing.
        let trailer = self.scan_trailer(scan_number);
        let precursor = trailer.and_then(|t| t.monoisotopic_mz);
        let energy = trailer.and_then(|t| t.activation_energy);
        let supplemental = trailer.and_then(|t| t.supplemental_activation_energy);
        crate::scan_filter::build_filter_with_activation_into(
            event,
            entry,
            precursor,
            energy,
            supplemental,
            event.qualified_activation(self.version),
            self.source_cid_energy_ev(scan_number),
            out,
        );
        Some(())
    }

    /// Source CID energy (eV) from this scan's trailer, or from its explicitly
    /// linked method XML event when the trailer has no source CID energy.
    /// Method values are declared settings, not a decoded source-on flag.
    pub fn source_cid_energy_ev(&self, scan_number: u32) -> Option<f64> {
        self.source_cid_setting(scan_number)
            .map(|(energy, _)| energy)
    }

    /// Provenance of [`Self::source_cid_energy_ev`]: `trailer` or `instrument_method`.
    pub fn source_cid_energy_source(&self, scan_number: u32) -> Option<&'static str> {
        self.source_cid_setting(scan_number)
            .map(|(_, source)| source)
    }

    fn source_cid_setting(&self, scan_number: u32) -> Option<(f64, &'static str)> {
        let trailer = self.scan_trailer(scan_number)?;
        if let Some(energy) = trailer.source_cid_energy_ev {
            // Do not replace a present but invalid acquisition value with a method setting.
            return (energy.is_finite() && energy >= 0.0).then_some((energy, "trailer"));
        }
        // A malformed source CID field is not evidence that the trailer lacks it.
        if trailer.source_cid_field_present {
            return None;
        }
        let segment = trailer.method_scan_segment?;
        let event = trailer.method_scan_event?;
        self.source_cid_by_method_event
            .get(&(segment, event))
            .copied()
            .map(|energy| (energy, "instrument_method"))
    }

    /// Return all scan retention times (minutes) in scan order (1-based scan numbers).
    ///
    /// This is equivalent to collecting `scan_index[i].start_time` for every scan.
    /// The returned `Vec` is indexed by `scan_number - first_scan_number`.
    pub fn retention_times(&self) -> Vec<f64> {
        self.scan_index.iter().map(|e| e.start_time).collect()
    }

    /// Return a per-scan chromatogram as `(retention_time_min, tic)` pairs.
    pub fn tic_chromatogram(&self) -> Vec<(f64, f64)> {
        self.scan_index
            .iter()
            .map(|e| (e.start_time, e.total_current))
            .collect()
    }

    /// Return a per-scan base-peak chromatogram as `(retention_time_min, bpi, base_mz)` triples.
    pub fn bpc_chromatogram(&self) -> Vec<(f64, f64, f64)> {
        self.scan_index
            .iter()
            .map(|e| (e.start_time, e.base_intensity, e.base_mz))
            .collect()
    }

    /// Return the instrument method file path or name as stored in the
    /// sequence row. This is the name of the method used during acquisition
    /// (e.g. `"Standard_HCD.meth"`), not the embedded method text.
    ///
    /// See also [`Self::instrument_method_text`] for extracting the embedded
    /// XML/text method body from the file.
    pub fn instrument_method_name(&self) -> &str {
        &self.seq_row.inst_method
    }

    /// Attempt to extract the embedded instrument method text from the RAW file.
    ///
    /// Thermo RAW files embed the acquisition method as a UTF-16LE text or
    /// XML blob in the metadata region. This method scans the bytes between
    /// the start of the file and the scan data for the longest contiguous
    /// block of valid UTF-16LE text (at least 256 characters long) and returns
    /// it as a `String`.
    ///
    /// Returns `None` if no suitable text block is found or if the method was
    /// not embedded (`method_file_present == false`).
    ///
    /// Note: This is a best-effort extraction. The result is the raw text
    /// content; callers may wish to trim or parse it further. The method file
    /// is a compound file, so a block of text is not always one whole stream:
    /// it ends early where a stream's sectors are not adjacent, and it can
    /// run on into the bytes that follow a stream's recorded end.
    pub fn instrument_method_text<R: Read + Seek>(&self, source: &mut R) -> Option<String> {
        // Scan for the longest valid UTF-16LE text block (min 256 chars = 512 bytes).
        // Strategy: find aligned 2-byte sequences where every pair decodes to a
        // printable/whitespace Unicode scalar (U+0020..U+FFFD).
        self.method_window(source)
            .and_then(|window| extract_utf16le_text(&window, 256))
    }

    /// The metadata region that holds the embedded method file, or `None`
    /// when the file has no embedded method.
    fn method_window<R: Read + Seek>(&self, source: &mut R) -> Option<Vec<u8>> {
        if !self.raw_file_info.preamble.method_file_present {
            return None;
        }
        // Read metadata region: from byte 0 up to (but not including) scan data.
        // Cap at 512 KB to avoid reading very large files entirely.
        const MAX_WINDOW: u64 = 512 * 1024;
        let window_len = MAX_WINDOW.min(self.data_addr) as usize;
        if window_len < 4 {
            return None;
        }
        source.seek(std::io::SeekFrom::Start(0)).ok()?;
        let mut buf = vec![0u8; window_len];
        source.read_exact(&mut buf).ok()?;
        Some(buf)
    }
}

/// The text that method settings are parsed from: the method XML as the
/// method file's stream holds it, or else the longest block of text, for a
/// region that holds no such stream.
fn method_settings_text(window: &[u8]) -> Option<String> {
    crate::instrument_method::method_xml(window).or_else(|| extract_utf16le_text(window, 256))
}

/// Scan `buf` for the longest contiguous UTF-16LE text block of at least
/// `min_chars` characters and return it as a String. Returns `None` if no
/// such block exists.
fn extract_utf16le_text(buf: &[u8], min_chars: usize) -> Option<String> {
    if buf.len() < 2 {
        return None;
    }
    let mut best: Option<String> = None;
    let mut best_len = 0usize;

    // Try each even alignment (0 or 1 byte offset from start).
    for alignment in 0..2usize {
        let start = alignment;
        let usable = buf.len().saturating_sub(start);
        let n_units = usable / 2;
        if n_units < min_chars {
            continue;
        }

        let mut run_start = 0usize;
        let mut run_chars: Vec<u16> = Vec::with_capacity(min_chars);

        let flush = |run_chars: &Vec<u16>,
                     run_start: usize,
                     best: &mut Option<String>,
                     best_len: &mut usize| {
            if run_chars.len() >= min_chars {
                if let Ok(s) = String::from_utf16(run_chars) {
                    let _ = run_start; // suppress unused warning
                    if run_chars.len() > *best_len {
                        *best_len = run_chars.len();
                        *best = Some(s);
                    }
                }
            }
        };

        for i in 0..n_units {
            let off = start + i * 2;
            let u = u16::from_le_bytes([buf[off], buf[off + 1]]);
            let is_ok = matches!(u, 0x0009 | 0x000A | 0x000D | 0x0020..=0xFFFD);
            if is_ok {
                run_chars.push(u);
            } else {
                flush(&run_chars, run_start, &mut best, &mut best_len);
                run_start = i + 1;
                run_chars.clear();
            }
        }
        flush(&run_chars, run_start, &mut best, &mut best_len);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn the_default_open_keeps_neither_per_scan_record_stream() {
        let lean = OpenOptions::default();
        assert!(!lean.keep_scan_parameters);
        assert!(!lean.keep_instrument_log);
        assert_eq!(OpenOptions::spectra_only(), lean);

        let both = OpenOptions::with_records();
        assert!(both.keep_scan_parameters);
        assert!(both.keep_instrument_log);
        assert_eq!(lean.with_scan_parameters().with_instrument_log(), both);

        // Each builder asks for one stream, not both.
        assert_eq!(
            lean.with_scan_parameters(),
            OpenOptions {
                keep_scan_parameters: true,
                keep_instrument_log: false,
            }
        );
        assert_eq!(
            lean.with_instrument_log(),
            OpenOptions {
                keep_scan_parameters: false,
                keep_instrument_log: true,
            }
        );
    }

    fn inst_id_block(model1: &str, model2: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 12];
        bytes.extend(crate::test_util::pascal_string(model1));
        bytes.extend(crate::test_util::pascal_string(model2));
        bytes.extend(crate::test_util::pascal_string("SN01234"));
        bytes
    }

    /// InstID block (12 bytes + 8 strings), status-log header with two
    /// fields, then `times.len()` records; returns the bytes and the header
    /// end offset.
    fn status_log_stream(times: &[f32]) -> (Vec<u8>, u64) {
        use crate::test_util::pascal_string;
        let mut b = vec![0u8; 12];
        for s in ["Model", "Model", "SN1", "1.0", "", "", "", ""] {
            b.extend(pascal_string(s));
        }
        b.extend(2u32.to_le_bytes());
        for (code, label) in [(0xAu32, "Temp (C):"), (0x8, "Count:")] {
            b.extend(code.to_le_bytes());
            b.extend(0u32.to_le_bytes());
            b.extend(pascal_string(label));
        }
        let header_end = b.len() as u64;
        for (i, t) in times.iter().enumerate() {
            b.extend(t.to_le_bytes());
            b.extend((20.0f32 + i as f32).to_le_bytes());
            b.extend((i as i32).to_le_bytes());
        }
        (b, header_end)
    }

    fn decode(
        bytes: Vec<u8>,
        inst_log_addr: u64,
        n: u32,
        error_log_addr: u64,
    ) -> std::result::Result<(GenericDataHeader, Vec<StatusLogRecord>), String> {
        let mut r = BinaryReader::new(Cursor::new(bytes));
        read_status_log(&mut r, 0, inst_log_addr, n, error_log_addr, true)
    }

    #[test]
    fn status_log_decodes_time_and_fields() {
        let (bytes, header_end) = status_log_stream(&[0.5, 1.0, 1.5]);
        let end = bytes.len() as u64;
        let (header, records) = decode(bytes, header_end, 3, end).unwrap();
        assert_eq!(header.fields.len(), 2);
        assert_eq!(records.len(), 3);
        assert_eq!(records[1].time, 1.0);
        assert_eq!(records[1].record.get_f32("Temp (C):"), Some(21.0));
        assert_eq!(records[2].record.get_i32("Count:"), Some(2));
    }

    #[test]
    fn status_log_records_are_skipped_but_still_bounded_when_not_kept() {
        // The lean open reads the header and checks both boundaries without
        // parsing a record, so a schema is still reported and a layout this
        // decoder does not understand is still an error.
        let (bytes, header_end) = status_log_stream(&[0.5, 1.0, 1.5]);
        let end = bytes.len() as u64;
        let lean = |bytes: Vec<u8>, n, error_log_addr| {
            let mut r = BinaryReader::new(Cursor::new(bytes));
            read_status_log(&mut r, 0, header_end, n, error_log_addr, false)
        };
        let (header, records) = lean(bytes.clone(), 3, end).unwrap();
        assert_eq!(header.fields.len(), 2);
        assert!(records.is_empty());
        // One record fewer than the stream holds: the end no longer lines up.
        let err = lean(bytes.clone(), 2, end).unwrap_err();
        assert!(err.contains("but the error log starts at"), "{err}");
        // More records than the file can hold.
        let err = lean(bytes, 1_000_000, end).unwrap_err();
        assert!(err.contains("status-log records"), "{err}");
    }

    #[test]
    fn status_log_with_no_records_is_valid() {
        let (bytes, header_end) = status_log_stream(&[]);
        let (header, records) = decode(bytes, header_end, 0, header_end).unwrap();
        assert_eq!(header.fields.len(), 2);
        assert!(records.is_empty());
    }

    #[test]
    fn status_log_header_not_ending_at_record_address_is_an_error() {
        let (bytes, header_end) = status_log_stream(&[0.5]);
        let end = bytes.len() as u64;
        let err = decode(bytes, header_end + 4, 1, end).unwrap_err();
        assert!(err.contains("status-log header ends at"), "{err}");
    }

    #[test]
    fn status_log_records_not_ending_at_error_log_is_an_error() {
        // The run header claims one record fewer than the stream holds.
        let (bytes, header_end) = status_log_stream(&[0.5, 1.0]);
        let end = bytes.len() as u64;
        let err = decode(bytes, header_end, 1, end).unwrap_err();
        assert!(err.contains("but the error log starts at"), "{err}");
    }

    #[test]
    fn status_log_without_header_is_an_error() {
        let mut bytes = status_log_stream(&[]).0;
        bytes.truncate(bytes.len() - 40);
        bytes.extend([0xFFu8; 64]);
        let err = decode(bytes, 0, 0, 0).unwrap_err();
        assert!(err.contains("status-log header"), "{err}");
    }

    #[test]
    fn status_log_truncated_records_are_an_error() {
        let (mut bytes, header_end) = status_log_stream(&[0.5, 1.0]);
        bytes.truncate(bytes.len() - 2);
        let err = decode(bytes, header_end, 2, 0).unwrap_err();
        assert!(err.contains("status-log records"), "{err}");
    }

    #[test]
    fn status_log_non_finite_time_is_an_error() {
        let (bytes, header_end) = status_log_stream(&[0.5, f32::NAN]);
        let end = bytes.len() as u64;
        assert!(decode(bytes, header_end, 2, end).is_err());
    }

    fn records_at(times: &[f32]) -> Vec<StatusLogRecord> {
        times
            .iter()
            .map(|&time| StatusLogRecord {
                time,
                record: GenericRecord { values: Vec::new() },
            })
            .collect()
    }

    #[test]
    fn time_axis_is_whole_log_when_times_never_decrease() {
        assert_eq!(
            status_log_time_axis(&records_at(&[0.1, 0.2, 0.2, 0.3])),
            0..4
        );
        assert_eq!(status_log_time_axis(&[]), 0..0);
    }

    #[test]
    fn time_axis_skips_block_written_on_an_earlier_clock() {
        // A pre-acquisition block (60..72) then the acquisition (0..100).
        let log = records_at(&[60.0, 66.0, 72.0, 0.01, 25.0, 50.0, 75.0, 100.0]);
        assert_eq!(status_log_time_axis(&log), 3..8);
    }

    #[test]
    fn time_axis_skips_trailing_zero_time_record() {
        let log = records_at(&[0.1, 48.0, 96.0, 0.0]);
        assert_eq!(status_log_time_axis(&log), 0..3);
    }

    #[test]
    fn scan_sees_last_record_at_or_before_its_time() {
        let log = records_at(&[1.0, 2.0, 3.0]);
        let at = |rt| status_log_at(&log, rt).map(|r| r.time);
        assert_eq!(at(0.5), None);
        assert_eq!(at(1.0), Some(1.0));
        assert_eq!(at(2.5), Some(2.0));
        assert_eq!(at(99.0), Some(3.0));
        // A scan time equal to a record time after f32 rounding matches it.
        let log = records_at(&[6.602_834_5]);
        assert!(status_log_at(&log, 6.602_834_5_f64).is_some());
    }

    #[test]
    fn inst_id_models_prefer_second_string() {
        let mut bytes = vec![0xAAu8; 8];
        bytes.extend(inst_id_block("", "Orbitrap Exploris 120"));
        let mut r = BinaryReader::new(Cursor::new(bytes));
        let models = read_inst_id_models(&mut r, 8).unwrap();
        assert_eq!(models, ["Orbitrap Exploris 120", ""]);
    }

    #[test]
    fn inst_id_models_reject_implausible_length() {
        let mut bytes = vec![0u8; 12];
        bytes.extend_from_slice(&100_000u32.to_le_bytes());
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(read_inst_id_models(&mut r, 0).unwrap().is_empty());
    }

    // Regression tests for a fuzzer-found crash: with `first_scan = 0` and
    // `last_scan = u32::MAX`, the old `last_scan - first_scan + 1`
    // computation overflowed u32 and panicked under debug assertions.
    #[test]
    fn compute_num_scans_normal_range() {
        assert_eq!(compute_num_scans(1, 5), 5);
        assert_eq!(compute_num_scans(1, 1), 1);
    }

    #[test]
    fn compute_num_scans_last_before_first_is_zero() {
        assert_eq!(compute_num_scans(10, 3), 0);
    }

    #[test]
    fn compute_num_scans_saturates_instead_of_overflowing() {
        assert_eq!(compute_num_scans(0, u32::MAX), u32::MAX);
        assert_eq!(compute_num_scans(u32::MAX, u32::MAX), 1);
    }

    // Regression test for a second fuzzer-found crash: `data_addr +
    // entry.offset` (both untrusted u64 values) overflowed and panicked for
    // a crafted combination near u64::MAX.
    #[test]
    fn saturating_add_of_addr_and_offset_does_not_panic() {
        let data_addr = u64::MAX - 5;
        let offset = 100u64;
        assert_eq!(data_addr.saturating_add(offset), u64::MAX);
    }

    // Regression test for a third fuzzer-found crash: `read_scan` /
    // `read_scan_flat` / `read_scan_srm_v66` / `read_peaks_only` computed
    // `scan_number - first_scan_number` directly, which underflowed (and
    // panicked under debug assertions) whenever a requested `scan_number`
    // fell below the file's declared `first_scan_number` - reachable simply
    // by asking for an out-of-range scan on a file with a large
    // `first_scan_number`.
    #[test]
    fn scan_number_to_index_normal_case() {
        assert_eq!(scan_number_to_index(5, 1), Some(4));
        assert_eq!(scan_number_to_index(1, 1), Some(0));
    }

    #[test]
    fn scan_number_to_index_below_first_scan_is_none_not_a_panic() {
        assert_eq!(scan_number_to_index(0, 5), None);
        assert_eq!(scan_number_to_index(0, u32::MAX), None);
    }

    fn source_energies(text: &str) -> Vec<((u16, u16), f64)> {
        crate::instrument_method::source_cid_settings(text)
            .into_iter()
            .collect()
    }

    /// The layout of the method file behind issue #57. The document is one
    /// code unit longer than nine sectors, so its closing `>` is alone in a
    /// sector that lies after a directory sector.
    #[test]
    fn method_settings_survive_a_fragmented_stream() {
        let document = crate::test_util::method_document(&["20", "20"], 9 * 256 + 1);
        let mut window = vec![0u8; 1356];
        window.extend(crate::test_util::fragmented_method_file(&document, &[]));

        // The text scan ends at the break in the chain and runs on into the
        // directory sector, so what it returns is not a document.
        let scanned = extract_utf16le_text(&window, 256).unwrap();
        assert!(scanned.ends_with("</InstrumentSetupMethodAuditData"));
        assert!(source_energies(&scanned).is_empty());

        let text = method_settings_text(&window).unwrap();
        assert_eq!(text, document);
        assert_eq!(source_energies(&text), [((1, 1), 20.0), ((1, 2), 20.0)]);
    }

    /// A document that ends inside its last sector, with bytes of an earlier,
    /// longer document left after its recorded end.
    #[test]
    fn method_settings_stop_at_the_recorded_stream_length() {
        let document = crate::test_util::method_document(&["20"], 9 * 256 - 5);
        let mut file = crate::test_util::CompoundFileBuilder::new(3);
        file.directory_sector();
        let data = crate::test_util::utf16(&document);
        let sectors = file.sectors(&data, &crate::test_util::utf16("thod>"));
        file.stream("Data", sectors[0], data.len() as u64);
        let window = file.build();

        let scanned = extract_utf16le_text(&window, 256).unwrap();
        assert!(scanned.ends_with("</InstrumentSetupMethod>thod>"));
        assert!(source_energies(&scanned).is_empty());

        let text = method_settings_text(&window).unwrap();
        assert_eq!(text, document);
        assert_eq!(source_energies(&text), [((1, 1), 20.0)]);
    }

    /// A region with no compound file keeps the text scan.
    #[test]
    fn method_settings_fall_back_to_the_text_scan() {
        let document = crate::test_util::method_document(&["35.5"], 400);
        let mut window = vec![0u8; 1356];
        window.extend(crate::test_util::utf16(&document));
        window.extend([0u8; 64]);
        assert_eq!(method_settings_text(&window).unwrap(), document);
        assert_eq!(
            source_energies(&method_settings_text(&window).unwrap()),
            [((1, 1), 35.5)]
        );
        assert_eq!(method_settings_text(&[0u8; 2048]), None);
    }
}

#[cfg(test)]
mod dia_layout_tests {
    use super::*;
    use std::io::Cursor;

    fn events(levels: &[u8], primary_body: usize, dependent_body: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (index, &level) in levels.iter().enumerate() {
            let body_size = if level == 1 {
                primary_body
            } else {
                dependent_body
            };
            let mut preamble = vec![0u8; 136];
            preamble[..4].copy_from_slice(&[1, 1, 2, 1]);
            preamble[4] = 1;
            preamble[6] = level;
            preamble[11] = 5;
            preamble[40] = 4;
            bytes.extend(preamble);
            let mut body = vec![0u8; body_size];
            if level > 1 {
                body[..4].copy_from_slice(&1u32.to_le_bytes());
                body[4..12].copy_from_slice(&(350.0 + index as f64).to_le_bytes());
                body[12..20].copy_from_slice(&3.0f64.to_le_bytes());
                body[20..28].copy_from_slice(&32.0f64.to_le_bytes());
            }
            let fc = match body_size {
                96 => 8,
                136 | 152 => 64,
                208 => 120,
                _ => unreachable!(),
            };
            body[fc..fc + 8].copy_from_slice(&200.0f64.to_le_bytes());
            body[fc + 8..fc + 16].copy_from_slice(&2000.0f64.to_le_bytes());
            bytes.extend(body);
        }
        bytes
    }

    #[test]
    fn lumos_dia_layout_keeps_every_window_aligned() {
        let levels = [1, 2, 2, 2, 2];
        let bytes = events(&levels, 96, 152);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        // Both aggregate equations fit this stream, but only 232/288 aligns.
        assert_eq!(
            known_v66_body_sizes(&mut r, 5, end).unwrap(),
            Some((96, 152))
        );
        assert_eq!(r.position(), 0);
        for (index, level) in levels.into_iter().enumerate() {
            let event = ScanEvent::read(&mut r, 66, 96, 152).unwrap();
            assert_eq!(event.preamble.bytes[6], level);
            if level == 2 {
                assert_eq!(event.reactions.len(), 1);
                assert_eq!(event.reactions[0].precursor_mz, 350.0 + index as f64);
            }
        }
        assert_eq!(r.position(), end);
    }

    #[test]
    fn eclipse_variable_layout_stays_232_344() {
        let bytes = events(&[1, 2, 2, 3, 2], 96, 208);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            known_v66_body_sizes(&mut r, 5, end).unwrap(),
            Some((96, 208))
        );
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn variable_layout_is_not_mistaken_for_uniform_when_average_is_integral() {
        let bytes = events(&[1, 2], 96, 152);
        let end = bytes.len() as u64;
        assert_eq!(end % 2, 0);
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(
            known_v66_body_sizes(&mut r, 2, end).unwrap(),
            Some((96, 152))
        );
    }

    #[test]
    fn q_exactive_uniform_layout_is_not_reinterpreted_as_variable() {
        let bytes = events(&[1, 2, 2, 2, 2, 2, 2], 136, 136);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert_eq!(known_v66_body_sizes(&mut r, 7, end).unwrap(), None);
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn truncated_stream_cannot_validate_a_layout() {
        let mut bytes = events(&[1, 2, 2, 2, 2], 96, 152);
        let end = bytes.len() as u64;
        bytes.pop();
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(!matches_v66_event_layout(&mut r, 5, end, 96, 152).unwrap());
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn undefined_scan_type_does_not_validate_accidental_body_bytes() {
        let mut bytes = events(&[1, 2, 2, 2, 2], 96, 152);
        let end = bytes.len() as u64;
        bytes[232 + 288 + 7] = crate::ScanType::Undefined as u8;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(!matches_v66_event_layout(&mut r, 5, end, 96, 152).unwrap());
        assert_eq!(r.position(), 0);
    }

    #[test]
    fn count_and_end_must_match_the_complete_stream() {
        let bytes = events(&[1, 2, 2, 2, 2], 96, 152);
        let end = bytes.len() as u64;
        let mut r = BinaryReader::new(Cursor::new(bytes));
        assert!(!matches_v66_event_layout(&mut r, 4, end, 96, 152).unwrap());
        assert_eq!(r.position(), 0);
    }
}
