use super::*;

fn samples(ratio: f64) -> Vec<Sample> {
    orders()
        .iter()
        .enumerate()
        .flat_map(|(block, order)| {
            order.iter().enumerate().map(move |(position, &candidate)| {
                let cost = if candidate { ratio } else { 1.0 };
                Sample {
                    block,
                    position,
                    candidate,
                    frames: 48000,
                    sample_rate: 48000,
                    phase_cpu: cost,
                    phase_wall: cost,
                    process_cpu: cost * 2.0,
                    process_wall: cost * 2.0,
                }
            })
        })
        .collect()
}

#[test]
fn frozen_balanced_sequence_has_exactly_sixty_processes_per_arm() {
    let order = orders();
    assert_eq!(order, orders());
    assert_eq!(order.len(), 30);
    assert_eq!(
        order
            .iter()
            .filter(|o| **o == [false, true, true, false])
            .count(),
        15
    );
    assert_eq!(order.iter().flatten().filter(|v| **v).count(), 60);
}

#[test]
fn constant_ratio_and_reversed_temporal_drift_preserve_paired_result() {
    let mut input = samples(0.5);
    for reverse in [false, true] {
        for s in &mut input {
            let b: f64 = u32::try_from(if reverse { 29 - s.block } else { s.block })
                .unwrap()
                .into();
            let scale = 1.0 + b;
            s.phase_cpu = scale * if s.candidate { 0.5 } else { 1.0 };
            s.phase_wall = s.phase_cpu;
            s.process_cpu = s.phase_cpu * 2.0;
            s.process_wall = s.process_cpu;
        }
        let report = analyze(Role::Optimization, &input);
        assert_eq!(report.verdict, Verdict::Improved);
        for intervals in [
            &report.phase_cpu,
            &report.phase_wall,
            &report.process_cpu,
            &report.process_wall,
        ] {
            assert_eq!(
                intervals.iter().map(|i| i.length).collect::<Vec<_>>(),
                [1, 3, 5]
            );
            for i in intervals {
                assert!((i.ratio - 0.5).abs() < 1e-14);
                assert!((i.upper - 0.5).abs() < 1e-14);
            }
        }
    }
}

#[test]
fn missing_duplicate_wrong_order_work_and_invalid_metrics_do_not_pass() {
    let mut input = samples(0.5);
    input.pop();
    assert_eq!(
        analyze(Role::Optimization, &input).verdict,
        Verdict::Incomplete
    );
    let mut overflow = samples(0.5);
    for s in &mut overflow {
        s.frames = 1;
        s.sample_rate = u32::MAX;
        s.process_cpu = f64::MAX;
    }
    assert_eq!(analyze(Role::Control, &overflow).verdict, Verdict::Invalid);
    for mode in 0..8 {
        let mut input = samples(0.5);
        match mode {
            0 => input[0].position = input[1].position,
            1 => input[0].candidate = !input[0].candidate,
            2 => input[0].frames += 1,
            3 => input[0].sample_rate = 0,
            4 => input[0].phase_cpu = f64::NAN,
            5 => input[0].phase_wall = f64::INFINITY,
            6 => input[0].phase_cpu = 0.0,
            _ => input[0].process_cpu = -1.0,
        }
        assert_eq!(
            analyze(Role::Optimization, &input).verdict,
            Verdict::Invalid,
            "{mode}"
        );
    }
}

#[test]
fn strict_improvement_and_zero_margin_competitiveness_are_distinct() {
    assert_eq!(
        analyze(Role::Optimization, &samples(1.0)).verdict,
        Verdict::Inconclusive
    );
    assert_eq!(
        analyze(Role::Shipping, &samples(1.0)).verdict,
        Verdict::NoWorse
    );
    assert_eq!(
        analyze(Role::Shipping, &samples(1.00000000001)).verdict,
        Verdict::Worse
    );
    assert_eq!(
        analyze(Role::Control, &samples(1.0)).verdict,
        Verdict::Control
    );
    assert_eq!(
        analyze(Role::Regression, &samples(0.9)).verdict,
        Verdict::NoWorse
    );
    let bounds = vec![
        Interval {
            length: 1,
            ratio: 0.99,
            lower: 0.98,
            upper: 0.999,
        },
        Interval {
            length: 3,
            ratio: 0.99,
            lower: 0.98,
            upper: 1.0,
        },
        Interval {
            length: 5,
            ratio: 0.99,
            lower: 0.98,
            upper: 1.00000000001,
        },
    ];
    assert!(!all_pass(&bounds, false));
    assert!(!all_pass(&bounds, true));
    assert!(!worse(&bounds));
}

#[test]
fn moving_work_out_of_phase_and_wall_overlap_cannot_win() {
    let mut input = samples(0.5);
    for s in input.iter_mut().filter(|s| s.candidate) {
        s.process_cpu = 3.0;
        s.process_wall = 3.0;
    }
    assert_eq!(analyze(Role::Optimization, &input).verdict, Verdict::Worse);
    let mut input = samples(0.5);
    for s in &mut input {
        s.phase_wall = if s.candidate && s.block % 2 == 0 {
            1.2
        } else if s.candidate {
            0.8
        } else {
            1.0
        };
        s.process_wall = s.phase_wall * 2.0;
    }
    assert_eq!(
        analyze(Role::Optimization, &input).verdict,
        Verdict::Inconclusive
    );
}

#[test]
fn every_required_case_and_safety_guard_survives_matrix_aggregation() {
    assert_eq!(combine(&[]), Verdict::Incomplete);
    assert_eq!(
        combine(&[
            (Role::Optimization, Verdict::Improved),
            (Role::Control, Verdict::Control)
        ]),
        Verdict::Improved
    );
    assert_eq!(
        combine(&[(Role::Shipping, Verdict::NoWorse)]),
        Verdict::NoWorse
    );
    for failure in [
        Verdict::Worse,
        Verdict::Inconclusive,
        Verdict::Unavailable,
        Verdict::Incomplete,
        Verdict::Invalid,
        Verdict::RejectedSafety,
    ] {
        assert_eq!(
            combine(&[
                (Role::Shipping, failure),
                (Role::Shipping, Verdict::NoWorse)
            ]),
            failure
        );
        assert_eq!(
            combine(&[
                (Role::Shipping, Verdict::NoWorse),
                (Role::Shipping, failure)
            ]),
            failure
        );
    }
    assert_eq!(
        combine(&[
            (Role::Control, Verdict::Unavailable),
            (Role::Optimization, Verdict::Improved)
        ]),
        Verdict::Unavailable
    );
}
