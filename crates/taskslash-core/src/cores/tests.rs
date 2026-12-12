use super::*;

fn stored(chip: &str, p: usize, e: usize) -> Stored {
    Stored {
        efficiency_weight: 0.42,
        performance_rate: 6500.0,
        efficiency_rate: 2730.0,
        chip: chip.into(),
        performance_cores: p,
        efficiency_cores: e,
        measured_at: "2026-12-12T20:00:00.000Z".into(),
    }
}

fn m5() -> Machine {
    Machine {
        chip: "Apple M5".into(),
        performance_cores: 4,
        efficiency_cores: 6,
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("taskslash-cores-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

#[test]
fn a_matching_stored_weight_is_used() {
    let w = resolve(&Ok(Some(stored("Apple M5", 4, 6))), &m5());
    assert_eq!(w.value, 0.42);
    assert_eq!(w.measured_at.as_deref(), Some("2026-12-12T20:00:00.000Z"));
    assert_eq!(w.why_default, None);
}

#[test]
fn another_chip_or_core_count_falls_back_to_the_default() {
    let chip = resolve(&Ok(Some(stored("Apple M4", 4, 6))), &m5());
    assert_eq!(chip.value, DEFAULT_EFFICIENCY_WEIGHT);
    assert_eq!(chip.measured_at, None);
    assert_eq!(
        chip.why_default.as_deref(),
        Some("measured on Apple M4, this is Apple M5")
    );
    let count = resolve(&Ok(Some(stored("Apple M5", 4, 4))), &m5());
    assert_eq!(count.value, DEFAULT_EFFICIENCY_WEIGHT);
    assert!(count.why_default.unwrap().contains("this has 4 and 6"));
}

#[test]
fn a_missing_or_broken_file_falls_back_to_the_default() {
    let dir = scratch("broken");
    let path = dir.join(FILE);
    assert_eq!(read(&path), Ok(None));
    assert_eq!(resolve(&read(&path), &m5()), Weight::default());
    fs::create_dir_all(&dir).unwrap();
    fs::write(&path, "{not json").unwrap();
    let w = resolve(&read(&path), &m5());
    assert_eq!(w.value, DEFAULT_EFFICIENCY_WEIGHT);
    assert!(w.why_default.unwrap().contains("does not parse"));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_written_file_reads_back_whole_and_leaves_no_temp_file() {
    let dir = scratch("write");
    let path = dir.join(FILE);
    let s = stored("Apple M5", 4, 6);
    write(&path, &s).unwrap();
    assert_eq!(read(&path), Ok(Some(s.clone())));
    let mut again = s;
    again.efficiency_weight = 0.4;
    write(&path, &again).unwrap();
    assert_eq!(read(&path), Ok(Some(again)));
    let names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, [std::ffi::OsString::from(FILE)]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_rates_are_batches_per_cpu_second_and_the_weight_their_ratio() {
    assert_eq!(rate(6000, 1.0), 6000.0);
    assert_eq!(rate(3000, 1.5), 2000.0);
    assert_eq!(rate(10, 0.0), 0.0);
    assert_eq!(median(&mut [3.0, 1.0, 2.0]), 2.0);
    assert_eq!(median(&mut [4.0, 1.0, 2.0, 3.0]), 2.5);
    assert_eq!(median(&mut []), 0.0);
    // Three rounds of fake timings: the medians are 6400 and 2700.
    let p = median(&mut [rate(6400, 1.0), rate(6600, 1.0), rate(3000, 0.5)]);
    let e = median(&mut [rate(2700, 1.0), rate(2650, 1.0), rate(1400, 0.5)]);
    assert_eq!((p, e), (6400.0, 2700.0));
    assert_eq!(weight_of(e, p), 0.42);
    assert_eq!(weight_of(1.0, 0.0), 0.0);
}

#[test]
fn a_run_counts_the_share_of_its_ticks_on_its_own_kind() {
    let zero = [(0, 0), (0, 0), (0, 0), (0, 0)];
    let after = [(90, 100), (10, 100), (0, 100), (0, 100)];
    assert!((own_share(&zero, &zero, &after, 4.0, &[0, 1]) - 1.0).abs() < 1e-9);
    assert!((own_share(&zero, &zero, &after, 4.0, &[0]) - 0.9).abs() < 1e-9);
    assert!(own_share(&zero, &zero, &after, 4.0, &[2, 3]) < OWN_KIND);
    assert_eq!(own_share(&zero, &zero, &zero, 4.0, &[0]), 0.0);
}

#[test]
fn other_work_before_the_run_is_taken_off_and_a_hidden_run_fails() {
    // 10 busy ticks per CPU in the quarter second before: 40 over the run is other work.
    let base = [(0, 0), (0, 0), (0, 0), (0, 0)];
    let before = [(10, 25), (10, 25), (10, 25), (10, 25)];
    let after = [(150, 125), (50, 125), (50, 125), (50, 125)];
    assert!((own_share(&base, &before, &after, 4.0, &[0]) - 1.0).abs() < 1e-9);
    // Every CPU fully busy before and during: nothing left, so the run was not seen.
    let full = [(25, 25), (25, 25), (25, 25), (25, 25)];
    let after = [(125, 125), (125, 125), (125, 125), (125, 125)];
    assert_eq!(own_share(&base, &full, &after, 4.0, &[0]), 0.0);
}

#[test]
fn the_chip_is_the_first_model_name() {
    let info = "processor\t: 0\nmodel name\t: Intel(R) Core(TM) i7-12700\nprocessor\t: 1\nmodel name\t: other\n";
    assert_eq!(chip_of(info).as_deref(), Some("Intel(R) Core(TM) i7-12700"));
    assert_eq!(chip_of("processor : 0\n"), None);
}
