use rt_core::dynamic_push::{CAPABILITY, Selection, decode_sample};

#[test]
fn selector_is_bounded_and_encodes_only_ids() {
    let s = Selection::new(&[5, 1]).unwrap();
    assert_eq!(s.frame(7), [0xD1, 7, 5, 1, 0, 0, 0, 0]);
    assert!(Selection::new(&[1, 1]).is_none());
    assert!(Selection::new(&[0]).is_none());
    assert!(Selection::new(&[9]).is_none());
    assert!(Selection::new(&[1, 2, 3]).is_none());
}

#[test]
fn only_the_current_layout_and_generation_can_decode() {
    let s = Selection::new(&[5, 1]).unwrap();
    let frame = [0xD2, 7, 5, 0x03, 0x84, 1, 0x09, 0xC4];
    assert_eq!(decode_sample(&frame, s, 7), Some([Some(0.9), Some(2500.0)]));
    assert_eq!(decode_sample(&frame, s, 6), None);
    assert_eq!(
        decode_sample(&frame, Selection::new(&[1, 5]).unwrap(), 7),
        None
    );
    assert_eq!(decode_sample(&frame[..7], s, 7), None);
    assert_eq!(decode_sample(&CAPABILITY, s, 7), None);
    let single = Selection::new(&[3]).unwrap();
    assert_eq!(
        decode_sample(&[0xD2, 7, 3, 0x80, 0, 0, 0, 0], single, 7),
        Some([None, None])
    );
    assert_eq!(
        decode_sample(&[0xD2, 7, 3, 0x80, 0, 0, 1, 0], single, 7),
        None
    );
}
