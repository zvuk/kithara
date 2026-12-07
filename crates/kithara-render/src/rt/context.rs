use firewheel::node::{ProcInfo, ProcStore};
use kithara_signal::OutputContext;
use kithara_sync::SessionAnchor;
use kithara_warp::RenderContext;

#[derive(Debug, Default)]
enum ContextState {
    #[default]
    Unwritten,
    Ready(OutputContext),
    Invalid,
}

#[derive(Debug)]
struct RenderContextSlot {
    state: ContextState,
    tempos: Vec<SessionAnchor>,
}

/// Installs the preallocated slot shared by the Host transport writer and its
/// session-created Player nodes.
///
/// # Errors
///
/// Returns an error when the slot has already been installed.
#[doc(hidden)]
pub fn install_render_context(store: &mut ProcStore, capacity: usize) -> Result<(), &'static str> {
    store
        .insert(RenderContextSlot {
            state: ContextState::default(),
            tempos: Vec::with_capacity(capacity),
        })
        .map_err(|_| "render context store slot already exists")
}

/// Replaces the shared session render context for the current graph block.
///
/// # Errors
///
/// Returns an error when the Host did not install the slot before stream start.
#[doc(hidden)]
pub fn publish_render_context(
    store: &mut ProcStore,
    context: OutputContext,
    tempos: &[SessionAnchor],
) -> Result<(), &'static str> {
    let slot = store
        .try_get_mut::<RenderContextSlot>()
        .ok_or("render context store slot is missing")?;
    if tempos.len() > slot.tempos.capacity()
        || RenderContext::new(context.clone(), tempos).is_none()
    {
        slot.state = ContextState::Invalid;
        return Err("render tempo spans are invalid or exceed capacity");
    }
    slot.tempos.clear();
    slot.tempos.extend_from_slice(tempos);
    slot.state = ContextState::Ready(context);
    Ok(())
}

/// Invalidates the shared context so a later Player node cannot reuse an older
/// graph block.
///
/// # Errors
///
/// Returns an error when the Host did not install the slot before stream start.
#[doc(hidden)]
pub fn invalidate_render_context(store: &mut ProcStore) -> Result<(), &'static str> {
    replace(store, ContextState::Invalid)
}

fn replace(store: &mut ProcStore, next: ContextState) -> Result<(), &'static str> {
    let slot = store
        .try_get_mut::<RenderContextSlot>()
        .ok_or("render context store slot is missing")?;
    slot.state = next;
    Ok(())
}

/// Reads the context written for this exact process block.
///
/// # Errors
///
/// Returns an allocation-free diagnostic when the slot is absent, invalid, or
/// does not match `info` exactly.
#[doc(hidden)]
pub fn read_render_context<'a>(
    store: &'a ProcStore,
    info: &ProcInfo,
) -> Result<RenderContext<'a>, &'static str> {
    let slot = store
        .try_get::<RenderContextSlot>()
        .ok_or("render context store slot is missing")?;
    let context = match &slot.state {
        ContextState::Unwritten => {
            return Err("render context was not written before player processing");
        }
        ContextState::Ready(context) => context,
        ContextState::Invalid => return Err("render context is invalid"),
    };
    let frames = i64::try_from(info.frames)
        .map_err(|_| "render context does not match the player process block")?;
    let end = info
        .clock_samples
        .0
        .checked_add(frames)
        .ok_or("render context does not match the player process block")?;
    let output_frames = context.output_frames();
    if context.sample_rate() != info.sample_rate
        || i64::from(output_frames.start) != info.clock_samples.0
        || i64::from(output_frames.end) != end
    {
        return Err("render context does not match the player process block");
    }
    RenderContext::new(context.clone(), &slot.tempos).ok_or("render context is invalid")
}
