//! The Orbitrap Astral's analyzer code (CORPUS.md, "Astral analyzer code").
use sage_plus_raw::{Analyzer, RawFileReader};

// Public PRIDE PXD066701 CW0710_OldFAIMS_200pg__RA9_rep3_ch1_DIA200pg.raw
// (331,827,735 bytes, SHA-256 541bed19…). msconvert 3.0.26121 writes 879 FTMS
// MS1 scans and 35,151 ASTMS MS2 scans for it.
#[test]
#[ignore = "requires public PXD066701 Orbitrap Astral fixture"]
fn astral_ms2_events_carry_analyzer_code_7_rendered_astms() {
    let path = std::env::var("OPENTFRAW_ASTRAL_RAW").expect("set fixture path");
    let raw = RawFileReader::open_path(&path).unwrap();
    assert_eq!(raw.instrument_model, Some("Orbitrap Astral"));
    assert_eq!(raw.num_scans, 36030);
    let first = raw.run_header.sample_info.first_scan_number;
    let (mut ftms, mut astms) = (0, 0);
    for (i, event) in raw.scan_events.iter().enumerate() {
        let filter = raw.scan_filter(first + i as u32).unwrap();
        let level = event.preamble.bytes[6];
        match event.preamble.analyzer() {
            Some(Analyzer::FTMS) => {
                assert_eq!(level, 1, "{filter}");
                assert!(filter.starts_with("FTMS + p NSI Full ms "), "{filter}");
                ftms += 1;
            }
            Some(Analyzer::ASTMS) => {
                assert_eq!(level, 2, "{filter}");
                assert!(filter.starts_with("ASTMS + c NSI Full ms2 "), "{filter}");
                astms += 1;
            }
            other => panic!("scan {} analyzer {other:?}", first + i as u32),
        }
    }
    assert_eq!((ftms, astms), (879, 35151));
}
