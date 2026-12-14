pub(super) struct Tie {
    pub(super) trace: &'static str,
    pub(super) k: u64,
    pub(super) end: u64,
    pub(super) half_up_end: u64,
}

pub(super) struct Island {
    pub(super) trace: &'static str,
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) reset_power: f64,
}

pub(super) struct Consumer {
    pub(super) trace: &'static str,
    pub(super) active_count: usize,
    pub(super) quiet_windows: usize,
    pub(super) p75_lufs: f64,
    pub(super) reference_power: f64,
    pub(super) channels: u32,
    pub(super) percentile: f64,
    pub(super) threshold_lufs: f64,
}

#[derive(Clone, Copy)]
pub(super) struct Trace {
    pub(super) name: &'static str,
    pub(super) kind: &'static str,
    pub(super) rate: u32,
    pub(super) frames: u64,
    pub(super) revision: u64,
    pub(super) hz: f64,
    pub(super) peak: f64,
    pub(super) polarity: &'static [f64],
    pub(super) tone_frames: Option<u64>,
    pub(super) bars: &'static [Span],
    pub(super) windows: &'static [Span],
    pub(super) integrated_lufs: Option<f64>,
    pub(super) true_peak_dbtp: Option<f64>,
    pub(super) unweighted_rms: Option<f64>,
    pub(super) sum_powers: &'static [f64],
}

pub(super) struct Span {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) power: f64,
    pub(super) lufs: Option<f64>,
}

impl Span {
    const fn new(start: u64, end: u64, power: f64, lufs: f64) -> Self {
        Self {
            start,
            end,
            power,
            lufs: Some(lufs),
        }
    }

    const fn silent(start: u64, end: u64) -> Self {
        Self {
            start,
            end,
            power: 0.0,
            lufs: None,
        }
    }
}

pub(super) const TIES: Tie = Tie {
    end: 145546,
    half_up_end: 145547,
    k: 33,
    trace: "ties_44105",
};

pub(super) const ISLAND: Island = Island {
    end: 96000,
    reset_power: 0.005871221397943569,
    start: 48000,
    trace: "mono_48",
};

/// Strict `S3 > -70` selection; linear p75 uses `h=0.75*(count-1)`.
/// Inverse mean-channel power is `10^((p75+0.691)/10)/C`.
pub(super) const CONSUMER: Consumer = Consumer {
    active_count: 30,
    channels: 1,
    p75_lufs: -24.205751544482613,
    percentile: 0.75,
    quiet_windows: 1,
    reference_power: 0.004451689298596365,
    threshold_lufs: -70.0,
    trace: "phrase_48",
};

pub(super) const POWER_DB: f64 = 0.01;
pub(super) const LUFS_TOL: f64 = 0.01;
pub(super) const INTEGRATED_LU: f64 = 0.1;
pub(super) const TRUE_PEAK_DB: f64 = 0.1;

const MONO_48: Trace = Trace {
    name: "mono_48",
    kind: "sine",
    rate: 48000,
    frames: 144000,
    revision: 7,
    hz: 1000.0,
    peak: 0.1,
    polarity: &[1.0],
    tone_frames: None,
    bars: &[
        Span::new(0, 24000, 0.005871059327729823, -23.00383531004468),
        Span::new(24000, 90000, 0.005871383468157318, -23.003595543240618),
        Span::new(90000, 144000, 0.005871383468157319, -23.00359554324061),
    ],
    windows: &[Span::new(
        0,
        144000,
        0.005871329444752735,
        -23.00363550345539,
    )],
    integrated_lufs: Some(-23.00360664326338),
    true_peak_dbtp: Some(-19.994472495539092),
    unweighted_rms: None,
    sum_powers: &[],
};

/// Offline `scipy` 1.18.1 (`lfilter`, 4x `resample_poly`) / `numpy` 2.5.5 reference.
/// Source-zero state; PCM is `f32(sin(2*pi*hz*n/rate)*peak)` per original channel.
/// `DeMan` shelf: 1681.974450955533 Hz, Q=0.7071752369554196,
/// gain=3.999843853973347 dB, Vb exponent=0.4996667741545416.
/// RLB: 38.13547087602444 Hz, Q=0.5003270373238773, numerator `[1,-2,1]`.
/// Power is `sum(y_c^2)/(frames*C)`; S3 is `-0.691+10*log10(C*power)`.
/// Windows end at ties-even `k*rate/10`, `k=30..floor(10*N/rate)`, and span `3*rate`.
/// Tolerances: 0.01 dB power / 0.01 LU S3; 0.1 LU integrated / 0.1 dBTP peak.
pub(super) const TRACES: &[Trace] = &[
    MONO_48,
    Trace {
        name: "mono_44_1",
        rate: 44100,
        frames: 133300,
        bars: &[
            Span::new(0, 44100, 0.0058749502242945225, -23.000958086146596),
            Span::new(44100, 132300, 0.00587511237694751, -23.000838219547052),
            Span::new(132300, 133300, 0.005877507912112582, -22.999067775693312),
        ],
        windows: &[Span::new(
            0,
            132300,
            0.005875058326063181,
            -23.000878174712643,
        )],
        integrated_lufs: Some(-23.00084931816728),
        true_peak_dbtp: Some(-19.994527503395137),
        ..MONO_48
    },
    Trace {
        name: "stereo_48",
        polarity: &[1.0, 1.0],
        bars: &[Span::new(
            0,
            144000,
            0.005871329444752735,
            -19.993335546815576,
        )],
        windows: &[Span::new(
            0,
            144000,
            0.005871329444752735,
            -19.993335546815576,
        )],
        integrated_lufs: Some(-19.99330668662357),
        sum_powers: &[0.01174265888950547],
        ..MONO_48
    },
    Trace {
        name: "antiphase_48",
        polarity: &[1.0, -1.0],
        bars: &[Span::new(
            0,
            144000,
            0.005871329444752735,
            -19.993335546815576,
        )],
        windows: &[Span::new(
            0,
            144000,
            0.005871329444752735,
            -19.993335546815576,
        )],
        integrated_lufs: Some(-19.99330668662357),
        ..MONO_48
    },
    Trace {
        name: "bass_48",
        hz: 100.0,
        peak: 0.2,
        bars: &[Span::new(
            0,
            144000,
            0.015392387810146513,
            -18.817940031489773,
        )],
        windows: &[Span::new(
            0,
            144000,
            0.015392387810146513,
            -18.817940031489773,
        )],
        integrated_lufs: Some(-18.81523721424953),
        true_peak_dbtp: Some(-13.973872582259466),
        unweighted_rms: Some(0.1414213565492422),
        ..MONO_48
    },
    Trace {
        name: "treble_48",
        hz: 10000.0,
        peak: 0.20000000187865227,
        bars: &[Span::new(
            0,
            144000,
            0.05072451340016809,
            -13.638821104579586,
        )],
        windows: &[Span::new(
            0,
            144000,
            0.05072451340016809,
            -13.638821104579586,
        )],
        integrated_lufs: Some(-13.638818683595456),
        true_peak_dbtp: Some(-13.55622924213484),
        ..MONO_48
    },
    Trace {
        name: "silence_48",
        kind: "silence",
        hz: 0.0,
        peak: 0.0,
        bars: &[Span::silent(0, 144000)],
        windows: &[Span::silent(0, 144000)],
        integrated_lufs: None,
        true_peak_dbtp: None,
        ..MONO_48
    },
    Trace {
        name: "above_70",
        peak: 0.0004788304738677795,
        bars: &[Span::new(
            0,
            144000,
            1.346170327476997e-07,
            -69.39999986469087,
        )],
        windows: &[Span::new(
            0,
            144000,
            1.346170327476997e-07,
            -69.39999986469087,
        )],
        integrated_lufs: Some(-69.3999710044994),
        true_peak_dbtp: Some(-66.39083687969044),
        ..MONO_48
    },
    Trace {
        name: "below_70",
        peak: 0.0004170439068805852,
        bars: &[Span::new(
            0,
            144000,
            1.0211746274904617e-07,
            -70.59999984386566,
        )],
        windows: &[Span::new(
            0,
            144000,
            1.0211746274904617e-07,
            -70.59999984386566,
        )],
        integrated_lufs: None,
        true_peak_dbtp: Some(-67.59083673064728),
        ..MONO_48
    },
    Trace {
        name: "phrase_48",
        kind: "tone_then_silence",
        frames: 288000,
        revision: 11,
        tone_frames: Some(144000),
        bars: &[
            Span::new(0, 144000, 0.005871329444752735, -23.00363550345539),
            Span::new(144000, 288000, 4.209417211488088e-08, -74.44878027526528),
        ],
        windows: &[
            Span::new(0, 144000, 0.005871329444752735, -23.00363550345539),
            Span::new(4800, 148800, 0.005675712780057555, -23.150795901687975),
            Span::new(9600, 153600, 0.005479999997785612, -23.30319441691123),
            Span::new(14400, 158400, 0.005284287215513701, -23.461135853189067),
            Span::new(19200, 163200, 0.00508857443324179, -23.625038684474024),
            Span::new(24000, 168000, 0.00489286165096988, -23.795370640417804),
            Span::new(28800, 172800, 0.0046971488686979685, -23.97265675322497),
            Span::new(33600, 177600, 0.004501436086426058, -24.157489117994917),
            Span::new(38400, 182400, 0.004305723304154148, -24.3505388239457),
            Span::new(43200, 187200, 0.004110010521882237, -24.552570663016567),
            Span::new(48000, 192000, 0.003914297739610327, -24.76446142972383),
            Span::new(52800, 196800, 0.003718584957338416, -24.98722291874013),
            Span::new(57600, 201600, 0.003522872175066506, -25.22203114602008),
            Span::new(62400, 206400, 0.0033271593927945947, -25.470263930737705),
            Span::new(67200, 211200, 0.0031314466105226845, -25.733549883864477),
            Span::new(72000, 216000, 0.002935733828250774, -26.013833227893915),
            Span::new(76800, 220800, 0.002740021045978863, -26.31346101370348),
            Span::new(81600, 225600, 0.002544308263706953, -26.63530271515599),
            Span::new(86400, 230400, 0.0023485954814350418, -26.98291779011737),
            Span::new(91200, 235200, 0.0021528826991631315, -27.36079632273112),
            Span::new(96000, 240000, 0.001957169916891221, -27.774714682792304),
            Span::new(100800, 244800, 0.0017614571346193104, -28.232279209895857),
            Span::new(105600, 249600, 0.0015657443523473993, -28.74379146127554),
            Span::new(110400, 254400, 0.0013700315700754888, -29.323694251416907),
            Span::new(115200, 259200, 0.0011743187878035784, -29.993139908308677),
            Span::new(120000, 264000, 0.000978606005531668, -30.78492123379615),
            Span::new(124800, 268800, 0.0007828932232597574, -31.753974661812062),
            Span::new(129600, 273600, 0.0005871804409878467, -33.003284192236656),
            Span::new(134400, 278400, 0.00039146765871593607, -34.76404111566151),
            Span::new(139200, 283200, 0.0001957548764440257, -37.77387410438075),
            Span::new(144000, 288000, 4.209417211488088e-08, -74.44878027526528),
        ],
        integrated_lufs: Some(-23.226345424948985),
        ..MONO_48
    },
    Trace {
        name: "ties_44105",
        rate: 44105,
        frames: 145547,
        revision: 9,
        bars: &[
            Span::new(0, 50000, 0.00587493332122985, -23.000970581432505),
            Span::new(50000, 145547, 0.005875098073832845, -23.000848792572615),
        ],
        windows: &[
            Span::new(0, 132315, 0.005875053230964529, -23.0008819410994),
            Span::new(4411, 136726, 0.005875107281836074, -23.00084198590861),
            Span::new(8821, 141136, 0.005875107281836046, -23.000841985908632),
            Span::new(13231, 145546, 0.005875107281836052, -23.000841985908625),
        ],
        integrated_lufs: Some(-23.000851974671857),
        ..MONO_48
    },
    Trace {
        name: "at_70",
        peak: 0.00044687058472229503,
        bars: &[Span::new(
            0,
            144000,
            1.1724652818938214e-07,
            -70.00000008404069,
        )],
        windows: &[Span::new(
            0,
            144000,
            1.1724652818938214e-07,
            -70.00000008404069,
        )],
        integrated_lufs: Some(-69.99996012382636),
        true_peak_dbtp: Some(-66.99083747441708),
        ..MONO_48
    },
];
