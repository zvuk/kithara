use std::sync::mpsc;

use wgpu_vello::{
    Backends, Buffer, BufferAsyncError, BufferDescriptor, BufferTransition, BufferUsages,
    BufferUses, CommandEncoderDescriptor, Device, Extent3d, Instance, InstanceDescriptor, MapMode,
    PollType, Queue, TexelCopyBufferInfo, TexelCopyBufferLayout, Texture,
};

/// Shared wgpu instance configuration for offscreen Vello rendering.
pub(crate) fn vello_instance() -> Instance {
    Instance::new(&InstanceDescriptor {
        backends: Backends::PRIMARY,
        ..InstanceDescriptor::default()
    })
}

/// Copies a texture into `out` as packed RGBA8 with host-visible writes.
///
/// wgpu starts every copied row on a 256-byte boundary, so the rows are
/// unpadded on the way out. The caller owns the destination: a walk over a set
/// of pages fills the same buffer once per page instead of allocating one per
/// page.
///
/// # Errors
/// Fails when the device cannot be polled to completion or the staging buffer
/// cannot be mapped for reading.
pub(crate) fn read_back(
    device: &Device,
    queue: &Queue,
    texture: &Texture,
    size: (u32, u32),
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let (width, height) = size;
    let unpadded = width * 4;
    let padded = unpadded.div_ceil(256) * 256;
    let buffer = device.create_buffer(&BufferDescriptor {
        label: Some("kithara-readback"),
        size: u64::from(padded) * u64::from(height),
        usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        TexelCopyBufferInfo {
            buffer: &buffer,
            layout: TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
        },
        Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    encoder.transition_resources(
        std::iter::once(BufferTransition {
            buffer: &buffer,
            state: BufferUses::MAP_READ,
        }),
        std::iter::empty(),
    );
    queue.submit([encoder.finish()]);

    map_buffer(device, &buffer, size, padded, out)
}

fn map_buffer(
    device: &Device,
    buffer: &Buffer,
    size: (u32, u32),
    padded: u32,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let (width, height) = size;
    let unpadded = width * 4;
    let slice = buffer.slice(..);
    let (tx, rx) = mpsc::channel();
    slice.map_async(MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device
        .poll(PollType::Wait)
        .map_err(|error| format!("poll: {error}"))?;
    check_map_outcome(rx.try_recv())?;
    let mapped = slice.get_mapped_range();
    out.clear();
    out.reserve((unpadded * height) as usize);
    for row in 0..height {
        let start = (row * padded) as usize;
        out.extend_from_slice(&mapped[start..start + unpadded as usize]);
    }
    drop(mapped);
    buffer.unmap();
    Ok(())
}

fn check_map_outcome(
    outcome: Result<Result<(), BufferAsyncError>, mpsc::TryRecvError>,
) -> Result<(), String> {
    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("map readback buffer: {error}")),
        Err(error) => Err(format!("map readback callback did not complete: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use futures_lite::future::block_on;
    use kithara_test_utils::kithara;
    use wgpu_vello::{DeviceDescriptor, ErrorFilter, RequestAdapterOptions};

    use super::*;

    #[kithara::test(timeout(Long))]
    fn failed_map_returns_err_instead_of_zero_pixels() {
        let instance = vello_instance();
        let adapter = block_on(instance.request_adapter(&RequestAdapterOptions::default()))
            .expect("adapter for readback test");
        let (device, _queue) = block_on(adapter.request_device(&DeviceDescriptor::default()))
            .expect("device for readback test");

        let buffer = device.create_buffer(&BufferDescriptor {
            label: Some("kithara-readback-destroyed"),
            size: 256 * 4,
            usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        buffer.destroy();

        device.push_error_scope(ErrorFilter::Validation);
        let mut out = Vec::new();
        let result = map_buffer(&device, &buffer, (4, 4), 256, &mut out);
        let _ = block_on(device.pop_error_scope());

        let err = result.expect_err("mapping failure must return Err instead of zero pixels");
        assert!(
            err.contains("map readback buffer"),
            "unexpected mapping error: {err}"
        );
        assert!(
            out.is_empty(),
            "failed readback must not populate output pixels"
        );
    }

    #[kithara::test]
    fn missing_map_callback_returns_err() {
        let err = check_map_outcome(Err(mpsc::TryRecvError::Empty))
            .expect_err("missing map callback must return Err");
        assert!(
            err.contains("callback did not complete"),
            "unexpected missing-callback error: {err}"
        );
    }
}
