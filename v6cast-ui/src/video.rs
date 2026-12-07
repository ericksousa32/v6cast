//! The host's picture inside the interface: the video renderer of
//! `v6cast-media` draws through an egui paint callback, so the picture sits
//! where egui puts it and the controls are drawn over it.
//!
//! The renderer lives in egui-wgpu's callback resources. The window uploads
//! each new picture there ([`upload`]); the interface only places the shape
//! ([`shape`]).

use egui::Rect;
use egui_wgpu::{CallbackResources, CallbackTrait};
use v6cast_media::{Renderer, Viewport, YuvFrame};

/// The video renderer, kept with egui-wgpu's callback resources.
pub struct VideoLayer(Renderer);

/// Adds the video renderer to egui's: it draws into the same targets, of
/// `format` (not sRGB).
pub fn install(
    egui: &mut egui_wgpu::Renderer,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    format: wgpu::TextureFormat,
) {
    egui.callback_resources.insert(VideoLayer(Renderer::new(
        device.clone(),
        queue.clone(),
        format,
    )));
}

/// Uploads a new picture; it is drawn from the next frame on.
pub fn upload(resources: &mut CallbackResources, frame: &YuvFrame) {
    if let Some(layer) = resources.get_mut::<VideoLayer>() {
        layer.0.upload(frame);
    }
}

/// Forgets the picture, so the next session does not start on the last
/// one of the previous.
pub fn clear(resources: &mut CallbackResources) {
    if let Some(layer) = resources.get_mut::<VideoLayer>() {
        layer.0.clear();
    }
}

/// A shape that draws the last picture inside `rect`, centred with its
/// aspect ratio kept. The rest of `rect` is left as it is: fill it first.
pub fn shape(rect: Rect) -> egui::Shape {
    egui_wgpu::Callback::new_paint_callback(rect, Picture).into()
}

struct Picture;

impl CallbackTrait for Picture {
    fn paint(
        &self,
        info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        let Some(layer) = resources.get::<VideoLayer>() else {
            return;
        };
        let area = info.viewport_in_pixels();
        let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
            u32::try_from(area.left_px),
            u32::try_from(area.top_px),
            u32::try_from(area.width_px),
            u32::try_from(area.height_px),
        ) else {
            return;
        };
        layer.0.draw(
            pass,
            Viewport {
                x,
                y,
                width,
                height,
            },
        );
    }
}
