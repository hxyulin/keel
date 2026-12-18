use super::*;

fn model(window: u64) -> Model {
    Model::new(Config {
        cache: [32, 8, 2],
        page: 32,
        tlb_entries: 2,
        counters: 4,
        history_bits: 0,
        fill_window: window,
        focus: None,
        candidates: vec![(4, 0)],
    })
    .unwrap()
}

fn phase(model: &mut Model, events: &[(u64, u64, u32)]) -> (Value, Data) {
    let mut bytes = Vec::new();
    for (pc, addr, size) in events {
        bytes.extend(pc.to_le_bytes());
        bytes.extend(addr.to_le_bytes());
        bytes.extend(size.to_le_bytes());
    }
    model.run(&bytes[..], bytes.len() as u64).unwrap()
}

#[test]
fn touching_the_last_byte_and_crossing_a_line_and_page() {
    let mut m = model(0);
    let (cold, _) = phase(&mut m, &[(16, 31, 1), (20, 31, 2)]);
    for kind in ["l1d", "dtlb"] {
        assert_eq!(cold[kind]["total"], 3);
        assert_eq!(cold[kind]["top"], json!([[16, 1], [20, 1]]));
    }
}

#[test]
fn pending_hits_do_not_extend_the_original_window() {
    // Branch events don't advance the memory clock. Two subsequent accesses
    // merge, then the line is ready, even though it was just accessed.
    let events = [(4, 0, 8), (8, 1, 0), (12, 1, 1), (12, 2, 1), (16, 3, 1)];
    let (row, data) = phase(&mut model(2), &events);
    assert_eq!(row["l1d"]["fills"], 1);
    assert_eq!(row["l1d"]["merged"], 2);
    assert_eq!(row["l1d"]["misses"], 3);
    assert_eq!(row["l1d"]["top"], json!([[12, 2], [4, 1]]));
    for (window, misses) in data.sweep() {
        let (direct, _) = phase(&mut model(window), &events);
        assert_eq!(direct["l1d"]["misses"], misses);
    }
}

#[test]
fn lru_only_evicts_the_conflicting_set_even_while_pending() {
    let events = [0, 8, 16, 0, 32, 8, 16].map(|addr| (4, addr, 1));
    let (row, _) = phase(&mut model(8), &events);
    assert_eq!(row["l1d"]["fills"], 5);
    assert_eq!(row["l1d"]["merged"], 2);
}

#[test]
fn between_calls_requests_drain_but_cache_and_predictor_stay_warm() {
    let mut m = model(MAX_WINDOW);
    let events = [(4, 1, 0), (8, 8, 1), (8, 32, 1)];
    let (cold, _) = phase(&mut m, &events);
    let (repeat, _) = phase(&mut m, &events);
    for kind in ["l1d", "dtlb", "branch"] {
        assert_ne!(cold[kind]["misses"], 0);
        assert_eq!(repeat[kind]["misses"], 0);
    }
    assert_eq!(m.candidates[0].misses, 0);
}

#[test]
fn out_of_scope_events_train_models_and_advance_time() {
    let mut m = model(1);
    m.config.focus = Some((16, 32));
    let (row, _) = phase(
        &mut m,
        &[(32, 1, 0), (32, 0, 1), (32, 8, 1), (16, 0, 1), (16, 1, 0)],
    );
    for kind in ["l1d", "dtlb", "branch"] {
        assert_eq!(row[kind]["total"], 1);
        assert_eq!(row[kind]["misses"], 0);
    }
}

#[test]
fn saturating_counter_and_history() {
    let mut plain = Predictor::new(4, 0).unwrap();
    let mut history = Predictor::new(4, 1).unwrap();
    for taken in [true, false].repeat(4) {
        plain.observe(0, taken);
        history.observe(0, taken);
    }
    assert_eq!((plain.misses, history.misses), (8, 1));
    let mut saturated = Predictor::new(1, 0).unwrap();
    for taken in [true, true, true, false, false, false, false, true, true] {
        saturated.observe(0, taken);
    }
    assert_eq!(saturated.misses, 5);
}

#[test]
fn invalid_geometry_and_overflow_are_errors() {
    assert!(Cache::new(24, 8, 2).is_err());
    assert!(Predictor::new(4, 65).is_err());
    let mut record = [0; 20];
    record[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    record[16] = 2;
    assert!(model(0).run(&record[..], 20).is_err());
}
