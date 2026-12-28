use kithara_ui::{
    draw::{DrawListBuilder, Rect},
    region::{Error, Frame, Region, Source, Wave},
    render::{Skin, WaveBands, WaveBucket},
};

pub(crate) const SOURCE: Source = Source {
    key: 9,
    revision: 7,
};
pub(crate) const REGION: Region = Region {
    source: SOURCE,
    extent: [0., 100.],
    trim: [10., 90.],
    fade: [30., 50.],
    step: 1.,
};
pub(crate) const AREA: Rect = Rect {
    x: 0.,
    y: 0.,
    w: 200.,
    h: 80.,
};

pub(crate) fn backdrop(
    layer: &mut DrawListBuilder,
    frame: Frame,
    skin: &Skin,
    audio: bool,
) -> Result<(), Error> {
    if audio {
        let level = if frame.source == SOURCE { 120 } else { 200 };
        Wave {
            source: frame.source,
            buckets: &[WaveBucket::from([level; 8]); 100],
            bands: WaveBands::Three,
        }
        .backdrop(layer, frame, skin)?;
    } else {
        layer.fill_rect(
            Rect {
                w: frame.axis.cursor(frame.bounds),
                ..frame.bounds
            },
            skin.palette.danger,
        );
    }
    Ok(())
}
