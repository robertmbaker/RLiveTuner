use rt_core::dynamic_push_v2::{Layout, MAX_FAST, Receiver, sample};

#[test]
fn capacity_preserves_fragment_identity_and_limits() {
    // IDs 1–60 in this test are synthetic; binding Not in Catalog is never enabled.
    let fast = (1u64 << 12) - 1;
    let slow = ((1u64 << 60) - 1) ^ fast;
    let layout = Layout::new(fast, slow).expect("12 fast + 48 slow must fit");
    assert!(Layout::new(fast | (1 << 60), slow).is_none());
    assert!(Layout::new(fast, slow | (1 << 60)).is_none());
    assert!(Layout::new(fast, slow | 1).is_none());
    assert_eq!(layout.fragment_ids(19), Some([58, 59, 60]));
    assert_eq!(layout.fragment_ids(20), None);
    let mut rx = Receiver::default();
    let last = sample(41, 31, 19, [-5, 60, i16::MIN]);
    assert!(rx.receive(layout, 40, &last).is_none());
    assert_eq!(
        rx.receive(layout, 41, &last),
        Some([Some((58, -5)), Some((59, 60)), Some((60, i16::MIN))])
    );
    assert!(rx.receive(layout, 41, &last).is_none());
    assert!(
        rx.receive(layout, 41, &sample(41, 0, 0, [1, 2, 3]))
            .is_some()
    );
    assert!(
        rx.receive(layout, 41, &sample(41, 31, 0, [1, 2, 3]))
            .is_none()
    );
    assert!(
        rx.receive(layout, 41, &sample(41, 16, 1, [4, 5, 6]))
            .is_none()
    );
    assert_eq!(v2_header(last), [0x9d, 0x3f]);
}

#[test]
fn wide_builds_put_slow_frames_after_six_fast_ones() {
    let fast = (1u64 << 18) - 1;
    let slow = ((1u64 << 60) - 1) ^ fast;
    assert!(Layout::new(fast, slow).is_none());
    let layout = Layout::with_max_fast(fast, slow, MAX_FAST).unwrap();
    assert!(Layout::with_max_fast(fast | (1 << 18), 0, MAX_FAST).is_none());
    assert_eq!(layout.fragment_ids(5), Some([16, 17, 18]));
    assert_eq!(layout.fragment_ids(6), Some([19, 20, 21]));
    assert_eq!(layout.fragment_ids(19), Some([58, 59, 60]));
    assert_eq!(layout.fragment_ids(20), None);

    // 48 slow channels reach the last index, 21
    let layout = Layout::with_max_fast(0, (1 << 48) - 1, MAX_FAST).unwrap();
    assert_eq!(layout.fragment_ids(5), None);
    let mut rx = Receiver::default();
    assert_eq!(
        rx.receive(layout, 3, &sample(3, 0, 21, [1, 2, 3])),
        Some([Some((46, 1)), Some((47, 2)), Some((48, 3))])
    );
}

fn v2_header(frame: [u8; 8]) -> [u8; 2] {
    [frame[0], frame[1]]
}
