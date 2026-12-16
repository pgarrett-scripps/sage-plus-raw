# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2026-12-16

- Added `scripts/local-gate.sh`, one command that runs every CI check a single Linux machine can run and reports which of the ten CI jobs it covered. It covers `rustfmt`, `clippy`, `test (ubuntu-latest)` (the unit and doc tests, then the gated public-fixture suite), `MSRV (1.85)`, `docs`, `cargo deny` and `publish dry-run` in full, and resolves, compiles and seeds the `crates/sage-plus-raw/fuzz` workspace, which is the part of `fuzz smoke` that does not need cargo-fuzz. `test (macos-latest)`, `test (windows-latest)` and the libFuzzer runs have no local substitute, and the script says so instead of being silent. `CONTRIBUTING.md` and `CLAUDE.md` name it as the check to run.
- **Breaking (Rust):** the instrument status log decodes. Its `GenericDataHeader` was looked for at the run header's `inst_log_addr`, which is where the records start, so no header was ever found and the log was always empty: all six public fixtures now decode 90 to 287 fields and 1 to 16 records, where they decoded 0 fields before. The header is read after the InstID block that follows the RunHeader, each record carries a leading Float32 time in minutes, and both boundaries are checked (the header must end at `inst_log_addr`, the records at `error_log_addr`). Files from version 57 are read, not only 64 and later. Layout source: Finnigan-0.0206d on CPAN (Gene Selkov, `Finnigan::InstrumentLogRecord`, `uf-log`); the time unit and the boundaries are measured on the corpus (upstream OpenTFRaw e5f4aff).
- **Breaking (Rust):** the status log is a time series, so a scan is matched to the last record written at or before its start time rather than to the record with its own index. `RawFileReader::inst_log` is a `Vec<StatusLogRecord>` (`time` plus the record), `inst_log_time_axis` is the longest run of records whose times never decrease (records from another clock, such as a block written before the acquisition, stay in the log but match no scan), and the new `RawFileReader::status_log_record` returns that record. A layout this reader does not understand is reported through `RawFileReader::status_log_error` and the new `Error::StatusLogNotDecoded`, never left as an empty log that looks valid, and it does not fail the open. With `OpenOptions::keep_instrument_log` off, the default, the header and both boundaries are still read and checked while the records are not parsed (upstream OpenTFRaw e5f4aff).
- **Breaking (Rust):** the typed trailer and status-log accessors read only the label each value is attested by, so a label that occurs in no corpus file is no longer tried: `ion_injection_time_ms` (`"Ion Inject Time (ms):"`), `monoisotopic_mz` (`"MS2 Isolation M/Z:"`, `"Isolation Center M/Z:"`, `"Precursor M/Z:"`), `isolation_width_mz` (`"MSn Isolation Width:"`, `"Isolation Width (M/Z):"`, `"MS2 Isolation Width (M/Z):"`), `activation_energy` (`"CE:"`, `"Normalized Collision Energy:"`, `"HCD Energy (eV):"`, `"Collision Energy (eV):"`) and `StatusLogEntry::ion_injection_time_ms` (`"Ion Inject Time (ms):"`). `possible_charge_states` reports the selected charge alone, since `"Possible Charge States:"` occurs in no corpus file, and `StatusLogEntry::spray_voltage` and `StatusLogEntry::capillary_temperature` are removed for the same reason. Such a label in another file is still readable by name through the trailer or status-log record itself (`OpenOptions::with_records`). None of the six public fixtures carries any removed label, and every fixture test, including the byte-for-byte filter strings, is unchanged. `ScanParams::supplemental_activation_energy` is kept, against upstream, because the two-clause EThcD filter this fork renders needs the HCD component (upstream OpenTFRaw b2418f2).
- **Breaking (Rust):** `ControllerType` keeps `Ms` and `Other`. The `Analog`, `Adc`, `Pda` and `Uv` variants are removed: no controller-kind byte is decoded, so nothing ever produced them (upstream OpenTFRaw b2418f2).
- An SRM scan filter no longer carries an ionization token. It was a fixed `NSI` (v63) or `ESI` (v66) that the file does not record, and the embedded methods of PXD056439 (NSI) and PXD041995 (H-ESI) contradict it. The filter of every scan in an SRM file changes from `+ c NSI SRM ms2 ...` to `+ c SRM ms2 ...`, and nothing else changes (upstream OpenTFRaw b2418f2).
- Preamble byte 32 (wideband) and the scan-filter token order cite the Finnigan Perl module (Gene Selkov), and the docstrings that described a trailer value by comparison with other software now say what the value is (upstream OpenTFRaw b2418f2).
- **Breaking (Rust):** `Activation` names only the byte-24 codes with corpus evidence, `HCD` (1) and `CID` (4). Every other non-zero code decodes as the new `Activation::Unknown(u8)`, which holds the raw byte, and `Activation::from_byte(0)` is `None`. The `MPID`, `ECD`, `IRMPD`, `PD`, `PQD`, `UVPD` and `SID` variants are removed: no public source documents those codes, and the corpus has no MSn scan with a well-formed scan event that uses one. `ETD` and `EThcD` stay, because this fork decodes them from a qualified v66 reaction tag or the preamble electron-transfer flag rather than from byte 24, and the preamble electron-transfer flag is now read only for a scan whose byte 24 is `HCD` or `CID` (new `Activation::is_named_code`). An `Unknown` activation renders no `@<method>` clause. Decoded filter strings and spectra are unchanged on every public fixture (upstream OpenTFRaw eb79dff).
- **Breaking (Rust):** `Peak::abundance` is `Peak::intensity`. The field, the locals that carry it and the text around it now use the term the rest of the crate already used for a peak's height: `SpectrumRecord::intensity`, `ScanIndexEntry::base_intensity`, the profile `(m/z, intensity)` pairs and every doc comment. Nothing else changes: the decoded `f32` is the same value read from the same bytes.
- Multi-range SIM scans decode. A scan packet's first header word is its number of mass ranges; a multi-range SIM packet stores each further range as an f32 pair after the 40-byte header and one count-prefixed peak list per range. The reader took the second range's bounds for a peak count and refused every such scan ("refusing to allocate 9144434688 bytes at offset 0x2c"). All 14 SIM scans of ProteoWizard's public `090701-LTQVelos-unittest-01.raw` now decode, and each range's summed intensity equals msconvert 3.0.26121's `SIM SIC` chromatogram point. A packet whose per-range lists do not fill its peak-list size is reported as `Error::CorruptData`. No other scan changes: 0 differing scans in 20,486,891 scans of 503 local acquisitions, compared on the centroid, profile and FT-label paths with two binaries. The public-fixture fetcher now also extracts digest-pinned members of ProteoWizard's `Reader_Thermo_Test.data.tar.bz2` at the pinned revision.
- Ion-trap (ITMS) profile m/z moves up one bin step. A profile without calibration coefficients is already on an m/z axis, and bin k sits at `first_value + (k + 1) * step`, so the profile covers (low, high]; the reader placed it at `first_value + k * step`. Every ITMS profile point of the public `IT-HCD-SPS.raw` (step 0.125) and `090701-LTQVelos-unittest-01.raw` (steps 0.0833 and 0.02) now equals msconvert's profile array, and the highest bin equals the scan index's base peak m/z. FTMS profiles and all centroid data are unchanged (0 differing scans over the same 503 acquisitions). The reference-array test covers both ion-trap files.
- **Breaking (Rust):** `Analyzer::ASTMS` (code 7) names the Asymmetric Track Lossless analyzer of the Orbitrap Astral (PSI-MS MS:1003379). Its MS2 events decoded as no analyzer and their filter strings began `MS + `; they now begin `ASTMS + `, the token msconvert writes, and `ScanMetadata::analyzer` is `Some(Analyzer::ASTMS)` instead of `None`. On the public PXD066701 Astral acquisitions every filter's analyzer token matches msconvert 3.0.26121 (35,151 ASTMS and 879 FTMS scans in one file). The 2,153,608 Astral MS2 scans among the 503 local acquisitions change exactly this way, with identical peak arrays, and nothing else changes. Gated test: `OPENTFRAW_ASTRAL_RAW`.
- **Breaking (Rust):** the enums that name a value decoded from the file are `#[non_exhaustive]`: `Analyzer`, `Polarity`, `ScanMode`, `MsPower`, `ScanType`, `Ionization`, `Activation`, `GenericType`, `GenericValue`, `ControllerType`, `DeviceFamily` and `ScanDataFormat`. A code a new instrument or file version brings can then be named in a minor release without breaking a caller. A `match` on any of them outside this crate needs a wildcard arm. `Error` is unchanged (still exhaustive); `ErrorKind` and `Operation` already were non-exhaustive.

## [0.2.0] - 2026-11-12

- **Breaking (Rust):** a reader no longer keeps a file's per-scan trailer and instrument-log records unless it is asked to. `OpenOptions::default` is now what `OpenOptions::spectra_only` is, so `RawFileReader::open`, `RawFileReader::open_path` and `SpectrumReader::open_path` keep only the compact `scan_trailers` table decoding reads: 550 MiB and 10 million allocations less for a 136k-scan Orbitrap file, which is a 3.91 GiB lower peak (11.651 to 7.745 GiB) and a 27.6% faster read stage on a five-file concurrent search in sage-plus. A caller that reads trailer or instrument-log fields beyond the ten decoding uses asks for the records with `OpenOptions::with_records` (or `OpenOptions::with_scan_parameters`/`with_instrument_log`) and `open_path_with`, and gets exactly what it got before.
- **Breaking (Rust):** asking a reader for records it was not given fails instead of looking like a record without the field: `RawFileReader::scan_parameters`, `scan_params`, `inst_log_record` and `status_log_entry` return `Result` rather than `Option`, with the new `Error::RecordsNotKept` (`ErrorKind::InvalidInput`) when the stream was not kept and `Error::InvalidScanNumber` when the scan is outside the file. `RawFileReader::open_options` reports what a reader was asked for, and `ScanParams` and `StatusLogEntry` derive `Debug`. The `scan_parameters` and `inst_log` fields are still public and are empty when the records were not kept.
- The trailer values decoding a scan reads are taken out of its record while the file is opened and kept in `RawFileReader::scan_trailers` (`ScanTrailer`, 136 bytes a scan), so `scan_metadata`, the rendered scan filter and `source_cid_energy_ev` no longer consult the records themselves. Editing a `scan_parameters` record after opening a file therefore no longer changes what those report; edit the matching `ScanTrailer` instead.
- `OpenOptions` plus `RawFileReader::open_with`, `RawFileReader::open_path_with` and `SpectrumReader::open_path_with` open a file without keeping its per-scan trailer and instrument-log records, which a caller that only decodes spectra never reads. On a 136k-scan Orbitrap acquisition (PXD028735), `OpenOptions::spectra_only` takes one open from 10,027,700 allocations and 756 MiB resident to 543,991 allocations and 79 MiB, 73.8 to 4.0 allocations a scan, and leaves the read loop's own allocations where they were (one 96-byte filter `String` a scan). Spectra, scan metadata, filter strings and source-CID settings are identical, asserted scan by scan over every public fixture in both include-profile modes.
- A record stream is decoded over one reusable `GenericRecord`: the label of each field is cloned only when the record does not already carry the schema's labels, a string value is written into the `String` already in its slot, and the bytes go through a buffer kept across records, instead of a `Vec` and one `String` per field per record. The decoded values and errors are unchanged.
- `ScanParams::faims_voltage_on` compares the trailer's text in place instead of lowercasing it into a new `String`, which it did once per scan.
- The centroid path fills a caller's m/z and intensity arrays straight from the scan's peak-list block, instead of collecting a `Vec<Peak>` per scan and copying it out; `RawFileReader::read_peaks_only` and its `Vec<Peak>` return are unchanged. Decoded output is identical: over the first 20,000 centroid and 8,000 profile scans of a 3.5 GB Q Exactive acquisition every m/z and intensity bit pattern, peak count, dropped-peak count and scan mode hashes the same as before. Measured exclusive with the order alternated, centroid decoding of 20,000 scans goes from 0.159 to 0.107 s per pass and profile decoding is unchanged.
- The TSQ/SRM readers (`read_flat_peaks`, `read_scan_srm_v66`, `read_scan_srm_v66_windows`) read each record's peak block or window table in one go and parse it from those bytes, as the Orbitrap/ion-trap peak list already did, instead of one four-byte read per field. Decoded values, their order, allocation caps and reported error offsets are unchanged.
- The README lists the six examples in `crates/sage-plus-raw/examples`, with what each one prints and the command line it takes.
- `ScanIndexEntry`'s documentation gave a version 66 entry as 92 bytes; it is 88, which is what the reader has always read. Measured on real acquisitions in both layouts: the bytes between the scan index and the trailer stream are exactly `num_scans * 88` in every version 66 file and `num_scans * 80` in a version 64 file.
- Unit tests for `ScanDataPacket::noise_at`, the `ScanParams` trailer accessors and `ScanIndexEntry::read` at all three entry widths; the MSRV job builds every target, not the library alone, so a 1.88-only API in a test or example is caught; and the fuzzers are seeded with deterministic malformed copies of the public fixtures (truncations, an unsupported version word, an implausible string length) as well as the fixtures themselves.

## [0.1.2] - 2026-11-11

- `try_extract_spectrum_into` decodes a scan into caller-owned m/z and intensity buffers and returns the rest as a `SpectrumHeader`, which `SpectrumHeader::into_record` rejoins with the arrays, so a loop over a file allocates its peak arrays once instead of once per scan. `try_extract_spectrum` and `try_extract_spectrum_arrays` keep their signatures and now share that path; peaks are validated as the buffers fill rather than in a pass afterwards.
- `iter_spectra_from_path` and `SpectrumReader` read spectra through the handle the file was parsed with, so a caller no longer carries a second handle on the same path, and `SpectrumReader` also reads a single scan by index or into caller-owned buffers. The decoded records are those `try_iter_spectra` produces for the same file.
- A per-scan reader is told where the scan starts and how long the file is (`RawFileReader::file_len`, read once while opening it), instead of seeking to the end of the file and back for the length and asking the stream its position again for every bounded read. Allocation caps and reported error offsets are unchanged; the seeks per scan drop from six to two on every reading path, including an existing caller's.
- Each scan's peak, label, noise and profile records are read in one go into a buffer reused across scans and parsed from those bytes at fixed offsets, instead of one four-byte read per field: about 2,364 reads per scan become one per record block, and the buffer is grown, never cleared. Decoded m/z and intensity values, allocation caps and reported error offsets are unchanged. Over 20,000 scans of a 67,599-scan Q Exactive acquisition, centroid decoding goes from 0.190 to 0.147 s and profile decoding of 8,000 scans from 1.78 to 0.92 s.
- `RawFileReader::scan_filter_into` and `scan_filter::build_filter_into` render a scan filter into a caller-owned `String`, and the renderer writes each field directly into it instead of building a temporary `String` per field and a `Vec` of reaction masses per scan. The rendered bytes are unchanged.

## [0.1.1] - 2026-11-09

- A trailer string with invalid UTF-16 (an unpaired surrogate) is decoded lossily instead of failing the whole file (upstream 9cb8b02).
- `freq_to_mz` returns NaN for a calibration coefficient layout it does not know, instead of the raw frequency; such peaks are then dropped and counted in `dropped_peaks` (upstream 2189a7f).
- The embedded method file is read as a Compound File Binary container, so source-CID settings are found in a fragmented stream and stop at the stream's recorded end (upstream 27ed603).
- An empty controller address table in the RawFileInfo preamble reports `Error::CorruptData` instead of indexing an empty table.
- ETD and EThcD activation is decoded from the electron-transfer flag at byte 120 of the version 66 scan-event preamble, for MS2 events whose reaction tag is unresolved; an EThcD scan filter renders a `@etd@hcd<supplemental energy>` clause. Scans that already resolved from the reaction tag are unchanged (evidence: upstream 47e2b76).

## [0.1.0] - 2026-10-10

- Renamed the package to `sage-plus-raw` (library `sage_plus_raw`) for Sage Plus.
- Decode scan events from their self-describing layout, falling back per file to the 1.4.1 fixed-size layouts, so every file opens and MS levels stay in step on EThcD, UVPD, SPS-MS3, ion-trap and negative-mode files.
- Every scan above MS1 has a precursor, including MSX, EThcD and SPS-MS3 scans.
- `master_scan_number` no longer reads the 0/1 "Master Index" flag; it uses "Master Scan Number" or the scan cycle.
- The isolation target no longer reads "MS2 Isolation Offset"; it has its own accessor.
- Invalid single peaks are dropped and counted in `dropped_peaks` instead of failing the scan.
- Removed mzML export, the openmassspec-core dependency, the Python bindings, the documentation site and the deprecated `extract_spectrum` and `iter_spectra`.
- Merged upstream OpenTFRaw 3.0.0 (profile calibration in 96-byte events, lock-mass counts, Lumos DIA boundaries, source CID).
- Prepared the crate for crates.io: the package ships LICENSE, NOTICE and README, and the metadata no longer points at the upstream repository.
- Added CI (fmt, clippy, tests on Linux, macOS and Windows, MSRV 1.85, docs, cargo deny, publish dry-run, fuzz smoke) and a tag-driven release workflow using crates.io Trusted Publishing.
- Added a code of conduct, issue forms, a release guide and a `cargo deny` policy. Removed the internal rc.2 review notes.

## [0.1.0-rc.2] - Unpublished candidate

- Deprecated lossy helpers and added strict full-precision arrays for native consumers.
- Added typed failure categories with operation, scan and packet-offset context while retaining source errors.
- Applied strict decoding to Python arrays and propagated output flush failures.
- Gated scientific FAIMS voltage on explicit enablement while preserving enabled zero voltage.
- Qualified stored spectra against independent centroid and profile references.
- Added bounded seeded fuzz CI, Python runtime checks and a deterministic JSON benchmark executable.

## [0.1.0-rc.1] - Unpublished launch candidate

- Prepared a distinct `opentfraw-reader` registry identity while retaining the `opentfraw` Rust library name and import alias.
- Added packaged license, attribution, support scope, API documentation and a strict streaming example.
- Added disposable registry dry-run checks while keeping real publishing guards enabled.
- Replaced inherited upstream publishing identities and removed the inherited website deployment configuration.
- Preserved existing private release tags and qualification evidence.

## [1.6.1-private.1] - 2026-09-26

- Qualified mixed v66 event records and preserved all four MSX reactions.
- Corrected isolation target selection and v66 HCD/ETD reaction-tag activation.
- Added strict spectrum extraction and iteration, source error propagation in mzML writers and an adapter error-checking method.
- Rejected lossy MSX, SPS, MS3 and unknown-activation mzML exports.
- Corrected emitted centroid mode, profile calibration validation and invalid peak array handling.
- Corrected instrument and SRM chromatogram PSI-MS terms.
- Removed invented SRM polarity, isolation width, reaction energy units and dangling precursor references.
- Added pinned, hash-verified public acquisition regressions to Linux, macOS and Windows CI, plus minimum Rust version and package verification.
- Retained legacy lossy extraction APIs for source compatibility and documented their limits.

[Unreleased]: https://github.com/pgarrett-scripps/sage-plus-raw/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/pgarrett-scripps/sage-plus-raw/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/pgarrett-scripps/sage-plus-raw/compare/v0.1.2...v0.2.0

# Upstream OpenTFRaw history

The entries below are upstream OpenTFRaw releases that this fork merged. Their
version numbers are OpenTFRaw versions, not `sage-plus-raw` versions.

## [3.0.0] - 2026-10-04

### Changed

- **Breaking (Rust):** `RawFileReader` gains the public
  `source_cid_by_method_event` map. Code that constructs this reader with a
  struct literal must initialize the new field; exhaustive destructuring must
  bind it or use `..`. Readers opened through `open_path` or `open` need no
  caller changes. Python users keep the existing API.

### Added

- Separate matched and configured lock-mass counts in Rust accessors, Python
  extras, canonical spectrum records, and mzML userParams, including status-log
  variants. Missing matched counts stay absent rather than becoming the
  configured count. The existing combined accessor and extra key retain their
  compatibility fallback; `scan_filter()` still leaves the unproven `lock`
  token unset. (#58)

### Fixed

- Orbitrap MS1 profiles in 96-byte event bodies now use the calibration
  coefficients after the acquisition window. This fixes frequency values
  returned as m/z on Fusion Lumos, Eclipse and Orbitrap Elite files; centroid
  spectra were unaffected.
- Fusion Lumos DIA scan events now validate the 232/288-byte layout before
  choosing a variable-length event family. This keeps isolation windows aligned
  across the complete PXD031322 event stream and preserves existing 232/344
  and uniform event layouts. (#44)
- Source CID energy now appears as `sid=<energy>` in scan filters when a
  positive per-scan trailer value or an explicitly linked method XML scan event
  supplies it. Source energy and its provenance also reach Python and mzML
  extra fields. Unknown source-on flags remain unset; method settings are
  never broadcast across unrelated scan events.

### Validation

- Verify trailer-free source-CID recovery on all 6,674 scans of a public
  negative-polarity Q Exactive Plus acquisition (GlycoPOST GPST000122).
  The embedded method supplies 70 eV for its MS1 and MS2 events. The original
  single-SIM 20 eV report remains unverified. (#57)

## [2.0.0] - 2026-09-28

### Added

- Python can stream complete canonical spectrum records and read canonical
  run metadata and chromatograms. Run extras preserve decoded sample,
  injection, workstation, and method fields.

### Changed

- **Breaking (Rust):** adopts `openmassspec-core` 2.0.0 (arrow 60). Python
  users are unaffected.

### Fixed

- `instrument_model` is now detected for files written without an embedded
  instrument method. When the pre-scan-data window names no model, the
  model strings of the InstID block that follows the MS RunHeader are
  matched against the registry instead. Files that already detected a model
  are unchanged. Layout confirmed on v57, v64, and v66 files. (#59)

## [1.6.0] - 2026-09-24

### Added

- `scan_metadata()` and `ScanMetadata`: every per-scan field of a
  `SpectrumRecord` except the peak arrays, plus the scan index's
  `scan_event`, `scan_segment` and `data_size` and the scan's analyzer.
  `extract_spectrum()` and the mzML writer are now built on it; mzML output is
  unchanged.
- Python `scan()`/`iter_scans()` dictionaries now carry `analyzer`,
  `faims_cv`, `isolation_target_mz`, `collision_energy_is_nce`, `activation`
  and `master_scan_number`.
- `extra` module: every decoded per-scan value without a first-class
  `openmassspec_core` field (resolution, AGC, lock mass, elapsed scan time,
  SPS masses, conversion parameters, instrument-status values and more, 41
  keys in all) is registered under a stable `opentfraw.*` key.
  `OpenTfRawSource` fills `SpectrumRecord::extra` with them, selectable with
  `OpenTfRawSource::with_extra_fields(ExtraFields::...)`. Python `scan()` carries
  them as an `extra` dict, `to_mzml()` takes `extra_fields` /
  `exclude_extra_fields`, and `opentfraw.extra_field_keys()` lists the keys.
- Python `scan_table()`: the metadata of every scan as columns (one list
  per `scan()` key, peak arrays excluded), ready for
  `pandas.DataFrame(raw.scan_table())`. It reads no peak data, so it runs
  about 9x faster than `iter_scans()` on the test fixture.
- The `openmassspec_core` adapter now fills `SpectrumRecord::analyzer`,
  `SpectrumRecord::acquisition_event_id` (from the scan index's scan event;
  `None` for the 0xFFFF sentinel) and `RunMetadata::analyzers`.

### Changed

- mzML output now has one `instrumentConfiguration` per analyzer used, each
  scan references its analyzer's configuration, and each spectrum carries an
  `acquisition event id` user parameter plus its `opentfraw.*` extra values as
  user parameters. With every extra field selected, mzML grows by roughly
  10-14% on the small-spectrum test files; `to_mzml(extra_fields=[])` or
  `ExtraFields::None` leaves the extras out.
- Python `scan()`/`iter_scans()` now read their metadata from
  `scan_metadata()`, the same derivation the mzML writer uses, so the two
  report the same values:
  - `collision_energy` falls back to the scan event's reaction energy when
    the trailer has none, as mzML already did. On the PRIDE test fixture this
    fills the value on all 894 MS2 scans, which were `None` before.
  - `precursor_mz` falls back to the trailer's isolation target before the
    scan event's reaction, as mzML already did.
  - On MS1 scans `charge`, `precursor_mz`, `isolation_width` and
    `collision_energy` are now `None`. They previously passed through trailer
    values that do not describe a precursor.
  - On SRM files `ms_level`, `polarity` and `scan_mode` now match mzML (2,
    `"+"` and `"centroid"`) instead of defaulting from the missing scan event.

## [1.5.0] - 2026-09-24

### Added

- Python `scan()`/`iter_scans()` dictionaries now carry `scan_event`,
  `scan_segment` and `data_size` (the scan index's event and segment indices
  and data packet size) and `scan_mode` (`"centroid"` or `"profile"`, from the
  scan event), all already decoded.

### Fixed

- Opening a file no longer fails with `unexpected end of file at offset 0x10`
  when the forward search for the scan-parameters schema meets a candidate
  that runs past the end of its search window. The candidate is skipped like
  any other that does not parse. Seen on short single-scan Orbitrap Exploris
  120 acquisitions: in a file with fewer than five scans no candidate matches
  the expected record size, so the first pass searches to the end of the
  window.
- Python `scan()`/`iter_scans()` `precursor_mz` now falls back to the scan
  event's first reaction when the trailer monoisotopic m/z is absent or zero,
  so MS2 scans whose trailer reports 0 no longer return `None` while their
  filter string shows the precursor.

## [1.4.1] - 2026-09-17

### Fixed

- `Profile::to_mz_intensity` applied the per-chunk fudge value as a frequency
  offset before conversion. It is an additive m/z correction applied after
  conversion; the old behaviour shifted Orbitrap profile m/z values by roughly
  1e-3 relative to the centroid peak list. Verified against centroid apexes
  across Q Exactive, HF-X, Exploris and Eclipse files.

## [1.4.0] - 2026-08-12

### Changed

- Adopt `openmassspec-core` 1.5.0. The new `SpectrumRecord`/`RunMetadata`
  `extra` and `acquisition_event_id` fields are defaulted (empty / `None`);
  no field is populated yet, so output is unchanged.

### Added

- Surfaced per-scan DIA and wideband flags in structured spectrum records and
  Python `scan()`/`iter_scans()` dictionaries. (#41)
- Added label headings and a heading-to-value mapping to Python `sample_info`,
  while retaining the existing ordered `user_labels` list. (#42)
- Added the Python `RawFile.ended` acquisition-end timestamp property. (#43)

## [1.3.7] - 2026-07-29

### Fixed

- Adapted to `openmassspec-core` 1.4.0's new `RunMetadata::acquisition_software_name`/
  `acquisition_software_version` fields (defaulted to `None` - this reader
  doesn't currently parse an Xcalibur software version string out of the
  RAW file's instrument method metadata). Bumped the declared
  `openmassspec-core` minimum to `"1.4.0"` to match. (#47)

## [1.3.6] - 2026-07-25

### Fixed

- Adapted to `openmassspec-core` 1.3.0's new `PrecursorInfo::ccs` and
  `RunMetadata::analyzers`/`instrument_serial_number` fields (defaulted,
  as none of the three are decoded here - Thermo instruments in this
  suite don't carry ion mobility).
- Declared `openmassspec-core` minimum was still `"1.2.0"`; now that the
  code needs 1.3.0's new fields to compile, bumped the declared minimum
  to `"1.3.0"` to match.

## [1.3.5] - 2026-07-20

### Security

- Length-prefixed reads and scan/error-log/scan-parameter counts read from
  a RAW file's headers are now checked against the file's actual remaining
  size before any allocation is attempted, instead of allocating first and
  letting the subsequent read fail. A crafted or corrupt file could
  previously declare an implausible count (e.g. a scan count derived from
  a bogus `last_scan` header field, or a peak/node count with no relation
  to the file's real size) and trigger a memory-exhaustion allocation
  before a single byte of the declared payload was read. (#26)
- Fixed several integer-overflow panics reachable from crafted/corrupt RAW
  files, found via the new fuzz harness (see below): u32 multiplication
  overflow in `PacketHeader` label-stream skip lengths, u32 addition
  overflow computing `num_scans` from `first_scan`/`last_scan`, u64
  addition overflow combining `data_addr` with a scan offset, and u32
  subtraction underflow converting a requested scan number to a scan-index
  offset when it fell below the file's declared `first_scan_number`. (#26)
- Added a `cargo-fuzz` harness (`crates/opentfraw/fuzz`) with two targets,
  `open` (`RawFileReader::open`) and `read_scan_peaks` (open + read every
  scan's peaks), and a 60-second smoke-test CI job gated on
  `crates/opentfraw/src/**` changing on pull requests. (#23, #26)

### Added

- `OpenTfRawSource::iter_chromatograms` (Sigilweaver/OpenTFRaw#39): wires the
  already-decoded per-scan chromatogram fields into
  `openmassspec_core::ChromatogramRecord`s so TIC, BPC, and SRM traces reach
  mzML output via the shared `<chromatogramList>` writer. Emits a total ion
  current chromatogram (`MS:1000235`) and a base-peak chromatogram
  (`MS:1000628`) from the scan index's `total_current` / `base_intensity`
  fields, and, for flat-peak SRM files (v63/v66), one selected reaction
  monitoring chromatogram (`MS:1000627`) per transition, grouping scans by
  `scan_event` with `precursor_mz` from the Q1 map and `product_mz` filled in
  only when a single Q3 window resolves unambiguously. No new binary parsing
  is involved. SRM chromatogram ids are disambiguated with the `scan_event`
  when two transitions share the same Q1/Q3 (e.g. a scheduled method
  re-monitoring the same pair across separate retention-time windows), since
  the indexed mzML writer keys its offset index by id. (contributed by
  @Nabejo)
- Unit tests for the pure-decode functions in `bytes.rs`, `header.rs`,
  `audit_tag.rs`, `generic_data.rs`, and `error_log.rs`, using hand-built
  byte fixtures (valid, truncated, and out-of-range cases). Also added
  regression tests in `reader.rs` and `scan_data.rs` for the allocation-cap
  and integer-overflow fixes above. (#23)
- `tests/` now has a pytest suite for the `opentfraw` Python bindings:
  a smoke test per `RawFile` method/property (peaks, profile,
  centroid_labels, scan, iter_scans, scan_filter, scan_parameters,
  status_log, error_log, controllers, instrument_method_text,
  sample_info, computer_name, controller_count, acquisition_date,
  created, to_mzml), asserting on shape/type/non-emptiness rather than
  exact values. A new `python-tests` CI job builds the extension with
  `maturin develop` and runs it against the same PRIDE RAW fixture
  `validate-mzml` already uses. (#21)
- CI now downloads a small corpus fixture (the same PRIDE PXD054004 LTQ
  FT file `validate-mzml` already uses) ahead of `cargo test`, so
  `crates/opentfraw/tests/conformance.rs` exercises a real decode path
  in CI instead of always skipping. Pilot for Sigilweaver/OpenMassSpec#5.

### Docs

- `docs/guide/reader.md`'s field table had drifted behind `RawFileReader`
  (listed 5 of 21 public fields). Regenerated the table from the struct,
  documented `controllers()`/`ControllerInfo`, and added a table for the
  scan-read methods (`read_scan`, `read_scan_labels`, `read_peaks_only`,
  `read_scan_flat`, `read_scan_srm_v66`) alongside `read_scan_peaks`. (#22)

### Fixed

- `to_msc_record` now populates `SpectrumRecord.faims_cv` from this
  crate's own `ScanParams::faims_cv()` decoding instead of hardcoding
  `None`. (#27)
- The workspace `openmassspec-core` dependency constraint was still
  `"1.0.0"`, even though `to_msc_record` has required the `faims_cv`
  field added in 1.2.0 since the previous release. A fresh resolution
  against 1.0.x or 1.1.x would fail to compile. Bumped the constraint
  to `"1.2.0"` to match what the code actually requires.

## [1.3.4] - 2026-07-15

### Fixed

- Bumped `openmassspec-core` to 1.2.0. That release added a required
  `SpectrumRecord.faims_cv` field, which broke this crate's build under
  any dependency resolution that picked up 1.2.0 (`to_msc_record`
  constructed the struct literal without it). Wiring real FAIMS CV data
  through (this crate's `ScanParams::faims_cv()` already decodes it) is
  tracked separately in #27; this release only restores the build.

## [1.3.3] - 2026-07-14

### Fixed

- `RunMetadata.start_timestamp` (mzML export) was hardcoded to `None`; it
  is now populated from `RawFileInfoPreamble::acquisition_date`, formatted
  as RFC 3339 via a new `acquisition_date_rfc3339()`. (#24)
- `RawFileInfoPreamble::acquisition_date()` previously only bounds-checked
  year/month/day (day against a flat 1-31), so out-of-range time-of-day
  fields (hour, minute, second, millisecond) or impossible dates (Feb 29
  on a non-leap year, Apr 31) were silently accepted and produced a wrong
  timestamp instead of `None`. All fields are now validated, including a
  leap-year-aware day-of-month bound.

## [1.3.2] - 2026-07-11

### Security

- Upgraded `pyo3` and `numpy` from 0.22 to 0.29, clearing RUSTSEC-2025-0020
  and RUSTSEC-2026-0177. The `cargo audit` CI job no longer needs to
  `--ignore` those advisories.

## [1.3.1] - 2026-07-10

### Changed

- Dependency renamed `openproteo-core` -> `openmassspec-core` (1.0.0),
  following the umbrella's rename from OpenProteo to OpenMassSpec.
  No behavioral change.
- `opentfraw-py` no longer opts out of the workspace's `unsafe_code = "forbid"`
  lint; it never contained an `unsafe` block, so this was a stale exception
  that had drifted out of sync with CONTRIBUTING.md's description of the
  policy. Also wires up the same `clippy::unwrap_used`/`expect_used` warn
  lint the core crate already carries.
- CI (`ci.yml`) now builds and tests on `windows-latest` in addition to
  Linux/macOS, matching the wheel targets `publish.yml` already ships.
- New `audit.yml` workflow runs `cargo audit` against the RustSec Advisory
  DB on dependency changes and weekly. Two pre-existing advisories against
  `pyo3` are temporarily ignored pending a version bump (#20).

### Internal

- `opentfraw-py`: extracted the repeated source-mutex-lock pattern (6 call
  sites) into a `RawFile::locked_source` helper.

## [1.3.0] - 2026-07-09

### Added

- `RawFile.sample_info` (Python): returns the sample-sheet / sequence-row
  metadata for the acquisition as a dict (`id`, `comment`, `vial`,
  `injection_volume`, `sample_weight`, `sample_volume`, `istd_amount`,
  `dilution_factor`, `user_labels`, `inst_method`, `proc_method`,
  `file_name`, `path`). The Rust core already decoded this
  (`RawFileReader::seq_row`); this exposes it to Python. (@Nabejo)
- `RawFile.error_log()` (Python): returns the acquisition error log as a
  list of `{"time": ..., "message": ...}` dicts, in log order (`time` is
  the acquisition-relative time in minutes). The Rust core already decoded
  this (`RawFileReader::error_log`); this exposes it to Python. (@Nabejo)
- `RawFile.status_log(scan_number)` (Python): returns the per-scan
  instrument status log as a `{label: value}` dict (or `None`). This is
  the instrument-state-over-time log (temperatures, voltages, pressures,
  ion counts, etc.), distinct from the trailer-extra values already
  surfaced by `scan_parameters()`. The Rust core already decoded these
  (`inst_log_record` / `GenericRecord`); this exposes them to Python.
  (@Nabejo)
- `RawFile.controllers()` (Python): returns a list of dicts (`index`,
  `is_ms_controller`, `controller_type`, `first_scan`, `last_scan`,
  `start_time`, `end_time`) enumerating every controller in a
  multi-detector RAW file (MS, UV, PDA, Analog channels alongside the
  main MS controller). Single-controller files (the common case) return
  a one-element list. The Rust core already decoded this
  (`RawFileReader::controllers`); this exposes it to Python. (@Nabejo)
- `RawFile.instrument_method_text()` (Python): best-effort extraction of
  the embedded acquisition method (UTF-16LE text/XML blob) from the RAW
  file's metadata region, or `None` if no suitable text block is found
  or no method was embedded. Distinct from `sample_info()`'s
  `inst_method` field, which is just the method file name. The Rust core
  already decoded this (`RawFileReader::instrument_method_text`); this
  exposes it to Python. (@Nabejo)
- `RawFile.computer_name`, `RawFile.controller_count`, and
  `RawFile.acquisition_date` (Python): surface the remaining fields of
  `RawFileReader::raw_file_info` that weren't already exposed indirectly
  through other bindings. `acquisition_date` is a Unix timestamp in
  seconds decoded from the raw-file-info preamble's discrete
  year/month/day/hour/minute/second/millisecond fields (new
  `RawFileInfoPreamble::acquisition_date` in the Rust core, using
  Howard Hinnant's public-domain civil-calendar arithmetic) - a
  different decoded timestamp from `RawFile.created` (the Xcalibur
  audit-tag FILETIME); the two are expected to agree since they record
  the same acquisition event, but come from independently-decoded
  fields. (@Nabejo)

## [1.2.1] - 2026-07-06

### Changed

- PyPI package now declares `keywords` (`mass-spectrometry`, `thermo`,
  `raw`, `proteomics`, `orbitrap`) so the package is findable via PyPI
  search; previously only the crates.io side had them.

## [1.2.0] - 2026-06-23

### Added

- `RawFile.profile(scan_number)` (Python): returns the raw profile spectrum as
  `(mz, intensity)` NumPy arrays, converting the frequency-domain bins via the
  scan event's calibration coefficients. The Rust core already decoded profile
  data (`ScanDataPacket.profile`, `Profile::to_mz_intensity`); this exposes it to
  Python, which previously surfaced centroids only. (@oskarsari)
- Per-peak FT label data decoding for PacketHeader scans. The previously
  skipped descriptor / unknown / triplet streams are now decoded:
  `ScanDataPacket` gains `resolutions` (per-peak resolution) and
  `noise_nodes` (the noise-vs-m/z function), plus `noise_at(mz)` to
  interpolate per-peak noise/baseline. New `RawFileReader::read_scan_labels`
  reads peaks + labels while skipping the profile signal, and the Python
  binding exposes `RawFile.centroid_labels(scan_number)` returning
  `mz`/`intensity`/`resolution`/`noise`/`baseline`/`signal_to_noise` arrays.
  (@oskarsari)
- `RawFile.scan_parameters(scan_number)` (Python): returns the per-scan generic
  ("trailer") parameters as a `{label: value}` dict (or `None`), mirroring the
  vendor reader's trailer-extra information. Keys are the instrument's own
  labels (e.g. `"HCD Energy V:"`, `"MS2 Isolation Width:"`); values keep their
  stored type. The Rust core already decoded these (`scan_parameters` /
  `GenericRecord`); this surfaces them to Python. (@oskarsari)
- `RawFile.created`: file creation (acquisition start) time as a Unix timestamp
  in seconds, read from the Xcalibur audit tag (a Windows FILETIME). The Rust
  core already parses this (`header.audit_start.time`); the bindings did not
  surface it. Note: Thermo records the instrument's local wall-clock there with
  no timezone, so interpreting the value as UTC reproduces that local wall-clock
  rather than a true UTC instant. (@oskarsari)
- `Error::UnsupportedOperation` variant for operations that require a specific
  scan-data format (e.g. `read_scan_labels` on a TSQ/SRM file).

### Fixed

- Orbitrap Exploris scan events: the frequency->m/z calibration coefficients
  and the MS2 precursor m/z are now decoded. The nparam/coefficients block is
  read immediately after the scan-window FractionCollector (offset 80 for the
  offset-64 FC family) instead of a fixed `body_size - 64`, which missed it on
  Exploris (body_size 136) and left the profile m/z mis-converted. Dependent
  MS2 scans whose reaction record starts at body offset 4 (Exploris) now have
  their precursor m/z and activation energy recovered. Q Exactive / Fusion
  decoding is unchanged. (@oskarsari)
- `profile()` and `centroid_labels()` now return a clear error when called on
  TSQ/SRM files instead of attempting to parse flat-peak data as a PacketHeader.

## [1.1.0] - 2026-05-31

### Added

- `CITATION.cff`: author identity (Nathan Riley + ORCID) and a
  scaffolded `identifiers:` block ready for the Zenodo concept DOI.
- `CONTRIBUTING.md`.
- Docusaurus build job in CI.

### Changed

- **Panic surface eliminated (WP17).** Parsers no longer call
  `unwrap()` in production code: a new `bytes` helper module
  (`read_u32/f64_le`) returns `Error::UnexpectedEof { offset,
  needed }`, and a `find_map` closure now uses `.ok()?` to preserve
  `Option`. Library crate carries
  `#![cfg_attr(not(test), warn(clippy::unwrap_used,
  clippy::expect_used))]`.
- Manifest hygiene (WP13): `homepage` set to <https://sigilweaver.app>
  and `documentation` link added.
- README badge block unified across the Sigilweaver portfolio.

## [1.0.6] - 2026-05-21

### Changed

- Depend on `openproteo-core = "1.0.0"` (was `0.1.0`, yanked).
- MSRV bumped from 1.75 to 1.85 (tracks `openproteo-core 1.0.0`).

## [1.0.5] - 2026-05-18

### Changed

- Depend on `openproteo-core = "0.1.0"` from crates.io (no source change;
  workspace dependency now carries an explicit registry version so the
  crate can be published).
- `SECURITY.md` added; coordinated-disclosure contact documented.

## [1.0.4] - 2026-05-17

### Changed

- Restructured to a Cargo workspace layout. The library crate is now at
  `crates/opentfraw/` and the Python bindings crate at
  `crates/opentfraw-py/`. The `pyproject.toml` is now at the repository
  root. No public API changes.

## [1.0.3] - 2026-05-17

### Fixed

- `python/pyproject.toml`: revert `readme` to `"README.md"` and restore
  `python/README.md` stub. Maturin sdist packaging prohibits `..` in
  archive paths, causing the 1.0.2 sdist build to fail on CI.

## [1.0.2] - 2026-05-17

### Changed

- Docs and source comments: replace em-dashes, en-dashes, smart quotes,
  and ellipsis characters with ASCII equivalents.

## [1.0.1] - 2026-05-17

### Changed

- README: standardize structure and docs link format (consistent with
  OpenTimsTDF and OpenWRaw).

## [1.0.0] - 2026-05-17

First stable release. The public API of `opentfraw` is now considered
stable and will follow semantic versioning. Format coverage is unchanged
from 0.1.0 (LTQ FT, Q Exactive HF, Orbitrap Fusion Lumos, Orbitrap
Exploris 480, TSQ Vantage, TSQ Quantiva, TSQ Altis).

### Added

- `ATTRIBUTION.md` (replaces `CREDITS.md`): tracks third-party notices for
  bundled data and vendored code.
- `publish.yml` GitHub Actions workflow: publishes the `opentfraw` crate
  to crates.io and the Python wheel to PyPI via OIDC Trusted Publishing
  on every `v*` tag push.

### Changed

- CI migrated from WarpBuild runners to standard GitHub-hosted
  (`ubuntu-latest`, `macos-latest`, `windows-latest`).
- Removed the `tools/` vendor SDK tree and `corpus/mzml/` binary corpus
  from repository history (git history rewritten; total size reduced from
  ~1.5 GB to ~660 KB).
- Removed "Pure-Rust" marketing language from `README.md` and related
  documentation (Python bindings use PyO3/maturin which pulls in a C
  compiler at build time).
- Renamed `CREDITS.md` to `ATTRIBUTION.md`.

## [0.1.0] - 2026-05-16

### Added

- Rust parser for the Thermo Fisher RAW mass spectrometry file
  format, no native or system dependencies.
- Reader API for top-level structures: `FileHeader`, `AuditTag`,
  `SeqRow`, `InjectionData`, `ASInfo`, `RawFileInfo`, `InstID`,
  `RunHeader`, `SampleInfo`.
- Per-scan API: scan-index entries, packet headers, profile chunks,
  centroid peaks, scan events, scan parameters (generic records).
- Error log and instrument log decoders.
- Robust instrument-model detection via byte scan.
- Frequency-to-m/z conversion using the per-segment calibration table.
- `examples/dump.rs`: dump the contents of a RAW file as plain text.
- `examples/to_mzml.rs`: convert a RAW file to mzML (centroid or
  profile; optionally indexed).
- Exercised on a multi-instrument PRIDE corpus (LTQ FT, Q Exactive HF,
  Orbitrap Fusion Lumos, Orbitrap Exploris 480, TSQ Vantage, TSQ
  Quantiva, TSQ Altis); mzML output checked for structural conformance
  against the PSI-MS mzML schema.
- Optional Python bindings (`opentfraw-py`, not published to crates.io).
- Format specification under `docs/docs/format/`.

### Out of scope

- Methods file (`MethodFile`) deep parse beyond byte-level layout.

[1.0.1]: https://github.com/Sigilweaver/OpenTFRaw/releases/tag/v1.0.1
[1.0.0]: https://github.com/Sigilweaver/OpenTFRaw/releases/tag/v1.0.0
[0.1.0]: https://github.com/Sigilweaver/OpenTFRaw/releases/tag/v0.1.0
