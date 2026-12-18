use kithara_platform::sync::Arc;

use crate::{
    atoms::{
        bar::preset::PresetData, deck::summary::Loaded, deck_tag::DeckTagData,
        design::crossfader::Drawn as CrossfaderDrawn, icon::glyph::GlyphData,
        painter::ControlPainter, wave::face::Drawn,
    },
    expand::Binding,
    hosts::controls::{Draws, Reading},
    masonry::retained::{
        MasonryHost, MasonryNode,
        mount::{Cx, NodeControl, painted, refreshing},
    },
    mount::{
        Preset,
        badge::deck_tag::host::DeckTag,
        deck::{
            summary::host::{Summary, snapshot},
            wave::host::Wave,
        },
        label::glyph::host::Glyph,
        panel::{lottie::host::Lottie, sprite::host::Sprite},
        scalar::crossfader::host::{Crossfader, Side},
    },
    render::document::Ctx,
};

pub(crate) type DataRefresh<Data> = Box<dyn Fn(&mut Data, Ctx<'_, '_>) -> bool>;

/// The half of a drawn control only a host that keeps its widgets needs.
///
/// An immediate host asks the document again every frame and never holds a
/// leaf across two. A retained one mounts the leaf once, so a control whose
/// picture follows more than its own endpoint says here how that leaf steps
/// itself afterwards, given the endpoint its reading came from.
pub(crate) trait Refresh: Draws {
    /// How a leaf that is mounted once steps itself afterwards, given the
    /// endpoint its reading came from.
    ///
    /// The name is passed rather than kept on the reading because only a
    /// retained host has anything to do with it: an immediate one asks the
    /// document again every frame and never holds a leaf across two.
    fn refresh(
        &self,
        read: Reading<'_>,
        endpoint: Option<&str>,
    ) -> Option<DataRefresh<<Self::Painter as ControlPainter>::Data>>;
}

impl Refresh for Wave<'_> {
    fn refresh(&self, read: Reading<'_>, _endpoint: Option<&str>) -> Option<DataRefresh<Drawn>> {
        let scope = read.scope.to_owned();
        let zoom = self
            .zoom
            .map(|binding| read.ctx.ui.resolve(binding.key).to_owned());
        Some(Box::new(move |data, ctx| {
            data.refresh(&ctx, &scope, zoom.as_deref())
        }))
    }
}

macro_rules! refreshing_control {
    ($ty:ty) => {
        impl NodeControl for $ty {
            fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
            where
                A: std::fmt::Debug + Send + 'static,
            {
                refreshing(self, host, cx)
            }
        }
    };
}

refreshing_control!(Wave<'_>);

impl Refresh for Preset {
    fn refresh(
        &self,
        _read: Reading<'_>,
        _endpoint: Option<&str>,
    ) -> Option<DataRefresh<PresetData>> {
        Some(Box::new(refresh))
    }
}

refreshing_control!(Preset);

fn refresh(data: &mut PresetData, ctx: Ctx<'_, '_>) -> bool {
    let active = Preset::active(data.items, ctx);
    replace_if_changed(&mut data.active, active)
}

fn replace_if_changed<T: PartialEq>(slot: &mut T, next: T) -> bool {
    if next == *slot {
        return false;
    }
    *slot = next;
    true
}

impl Refresh for Summary {
    fn refresh(&self, read: Reading<'_>, _endpoint: Option<&str>) -> Option<DataRefresh<Loaded>> {
        let scope = read.scope.to_owned();
        Some(Box::new(move |data, ctx| {
            replace_if_changed(data, snapshot(None, &ctx, &scope))
        }))
    }
}

refreshing_control!(Summary);

mod lottie {
    use super::{DataRefresh, Reading, Refresh, replace_if_changed};
    use crate::{
        atoms::picture::lottie::Standing,
        mount::panel::{
            lottie::host::{Lottie, flagged, standing},
            motion::seconds,
        },
    };

    impl Refresh for Lottie<'_> {
        /// A retained host mounts a leaf once and then only hears about it
        /// again if something says the leaf changed, so the artwork is stepped
        /// by asking its endpoint afresh rather than by the mount that built it.
        fn refresh(
            &self,
            read: Reading<'_>,
            endpoint: Option<&str>,
        ) -> Option<DataRefresh<Standing>> {
            let artwork = read
                .skin
                .artwork(read.ctx.ui.resolve(self.artwork))
                .cloned();
            let active_artwork = self
                .active_artwork
                .and_then(|name| read.skin.artwork(read.ctx.ui.resolve(name)).cloned());
            let flag = read.ctx.endpoint(self.active).map(ToOwned::to_owned);
            let endpoint = endpoint?.to_owned();
            let pass = self.seconds;
            Some(Box::new(move |data, ctx| {
                let showing = active_artwork
                    .as_ref()
                    .filter(|_| flag.as_deref().is_some_and(|flag| flagged(ctx.get(flag))))
                    .cloned()
                    .or_else(|| artwork.clone());
                replace_if_changed(
                    data,
                    standing(showing, pass, seconds(ctx.get(&endpoint).as_ref())),
                )
            }))
        }
    }
}

mod sprite {
    use super::{DataRefresh, Reading, Refresh, replace_if_changed};
    use crate::{
        draw::Image,
        mount::panel::{
            motion::seconds,
            sprite::host::{Sprite, frame},
        },
    };

    impl Refresh for Sprite {
        /// A retained host mounts a leaf once and then only hears about it
        /// again if something says the leaf changed, so the sheet is stepped by
        /// asking its endpoint afresh rather than by the mount that built it.
        fn refresh(
            &self,
            read: Reading<'_>,
            endpoint: Option<&str>,
        ) -> Option<DataRefresh<Option<Image>>> {
            let sheet = read.skin.sheet(read.ctx.ui.resolve(self.sheet)).cloned();
            let endpoint = endpoint?.to_owned();
            let pass = self.seconds;
            Some(Box::new(move |data, ctx| {
                let next = frame(sheet.as_ref(), pass, seconds(ctx.get(&endpoint).as_ref()));
                if next.as_ref().map(Image::id) == data.as_ref().map(Image::id) {
                    return false;
                }
                replace_if_changed(data, next)
            }))
        }
    }
}

refreshing_control!(Lottie<'_>);
refreshing_control!(Sprite);

impl Refresh for Glyph<'_> {
    fn refresh(
        &self,
        read: Reading<'_>,
        _endpoint: Option<&str>,
    ) -> Option<DataRefresh<GlyphData>> {
        let appearance = self.appearance(read.skin)?;
        let palette = Arc::clone(&read.skin.palette);
        let color = self.color.cloned();
        let active = self.active.cloned();
        Some(Box::new(move |data, ctx| {
            let next = appearance.data(
                ctx.flag(active.as_ref()),
                ctx.color_role(color.as_ref()),
                &palette,
            );
            replace_if_changed(data, next)
        }))
    }
}

impl NodeControl for Glyph<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        if self.active.is_some() || self.color.and_then(|color| color.binding()).is_some() {
            refreshing(self, host, cx)
        } else {
            painted(self, host, cx)
        }
    }
}

impl Refresh for DeckTag<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        _endpoint: Option<&str>,
    ) -> Option<DataRefresh<DeckTagData>> {
        let master = self.master.cloned();
        let active = self.active.cloned();
        Some(Box::new(move |data, ctx| {
            let next = DeckTagData {
                master: ctx.flag(master.as_ref()),
                active: active
                    .as_ref()
                    .is_none_or(|binding| ctx.flag(Some(binding))),
            };
            std::mem::replace(data, next) != *data
        }))
    }
}

impl NodeControl for DeckTag<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        if self.master.is_some() || self.active.is_some() {
            refreshing(self, host, cx)
        } else {
            painted(self, host, cx)
        }
    }
}

impl Refresh for Crossfader<'_> {
    fn refresh(
        &self,
        _read: Reading<'_>,
        _endpoint: Option<&str>,
    ) -> Option<DataRefresh<CrossfaderDrawn>> {
        let left = self
            .left
            .as_ref()
            .map(|side| (side.master.cloned(), side.active.cloned()));
        let right = self
            .right
            .as_ref()
            .map(|side| (side.master.cloned(), side.active.cloned()));
        Some(Box::new(move |data, ctx| {
            let tag = |flags: &Option<(Option<Binding>, Option<Binding>)>| {
                flags.as_ref().map(|(master, active)| DeckTagData {
                    master: ctx.flag(master.as_ref()),
                    active: active
                        .as_ref()
                        .is_none_or(|binding| ctx.flag(Some(binding))),
                })
            };
            let next = CrossfaderDrawn {
                value: data.value,
                left: tag(&left),
                right: tag(&right),
            };
            std::mem::replace(data, next) != *data
        }))
    }
}

impl NodeControl for Crossfader<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        let bound = |side: &Option<Side<'_>>| {
            side.as_ref()
                .is_some_and(|side| side.master.is_some() || side.active.is_some())
        };
        if bound(&self.left) || bound(&self.right) {
            refreshing(self, host, cx)
        } else {
            painted(self, host, cx)
        }
    }
}
