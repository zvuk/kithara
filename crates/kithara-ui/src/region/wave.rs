use crate::{
    atoms::wave::layers::{WindowBars, draw_window},
    draw::DrawListBuilder,
    region::{Error, Frame, Source},
    render::{Skin, WaveBands, WaveBucket},
};

/// Borrowed buckets cover the entire source extent in order.
#[derive(Clone, Copy)]
pub struct Wave<'a> {
    pub buckets: &'a [WaveBucket],
    pub source: Source,
    pub bands: WaveBands,
}

impl Wave<'_> {
    /// Draw inside the editor clip. The editor supplies the cursor.
    /// # Errors
    /// Reject buckets from another source or revision.
    pub fn backdrop(
        &self,
        layer: &mut DrawListBuilder,
        frame: Frame,
        skin: &Skin,
    ) -> Result<(), Error> {
        if self.source != frame.source {
            return Err(Error::Stale);
        }
        frame.axis.check(frame.extent)?;
        layer.fill_rect(frame.bounds, skin.rgba(skin.wave.background));
        draw_window(
            layer,
            frame.bounds,
            WindowBars {
                buckets: self.buckets,
                bands: self.bands,
                metrics: skin.wave,
                tones: skin.wave_tones.bands(self.bands),
                played: None,
                extent: frame.extent,
                viewport: frame.axis.viewport,
            },
        );

        Ok(())
    }

    /// Reject a late result before appending any commands.
    /// # Errors
    /// Return a stale source error for a different key or revision.
    pub fn paint(
        &self,
        list: &mut DrawListBuilder,
        frame: Frame,
        skin: &Skin,
    ) -> Result<(), Error> {
        let mut layer = list.child();
        self.backdrop(&mut layer, frame, skin)?;
        frame.paint_cursor(&mut layer, skin);
        list.clip(frame.bounds, layer.finish());
        Ok(())
    }
}
