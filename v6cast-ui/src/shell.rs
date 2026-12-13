//! The window: winit's event loop, the wgpu surface and egui drawn on it.
//!
//! The surface uses a non-sRGB format, as the video renderer of
//! `v6cast-media` writes gamma-encoded colour; egui draws correctly on it.
//! The video renderer shares egui's device and draws through a paint
//! callback ([`crate::video`]), so the controls are drawn over the picture.
//!
//! The threads of a session wake the event loop with [`Wake`] events: a new
//! picture of the host being watched, or of this computer's own share, waits
//! for the next frame, which uploads it to the GPU and draws it. Only the
//! latest picture of each layer waits: while the window is minimised the
//! system asks for no frames, and uploading every picture then would pile
//! up GPU copies that only a drawn frame frees.
//!
//! The window's icon: on Windows, the drawings in `v6cast.exe`'s resources
//! (see `build.rs`) at the sizes of the display's scale; on X11, a 64 px
//! picture. Wayland has no way to hand a window its icon: the desktop takes
//! it, and the name in the task bar, from the menu entry named by the
//! window's app id, [`APP_ID`] (`packaging/linux/install.sh` installs it).
//!
//! Everything that talks to the display server is dropped in
//! [`ApplicationHandler::exiting`], while the event loop still holds the
//! connection: the Wayland clipboard keeps a raw pointer to it, and freeing
//! it after the event loop crashes the program on close.

use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{ViewportId, ViewportInfo};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Icon, Window, WindowId};

use crate::app::App;
use crate::i18n::Lang;
use crate::prefs::{self, Store};
use crate::theme;
use crate::video::{self, Layer};
use crate::watch::{Notify, Wake};
use v6cast_media::YuvFrame;

/// The Wayland app id and the X11 window class: the menu entry
/// `v6cast.desktop` gives the window its icon and name there.
pub const APP_ID: &str = "v6cast";

/// The window icon where the system takes a picture (X11; Windows when its
/// resources are missing).
const ICON_PNG: &[u8] = include_bytes!("../assets/icon/png/v6cast-64.png");

/// How often the sessions are followed between frames while one runs.
const TICK_EVERY: Duration = Duration::from_millis(250);

/// Opens the window and runs until it is closed.
pub fn run() -> Result<(), String> {
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .map_err(|e| format!("cannot open a window: {e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = std::sync::Mutex::new(event_loop.create_proxy());
    let notify: Notify = Arc::new(move |wake| {
        // Fails only once the event loop is gone.
        let _ = proxy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send_event(wake);
    });
    let prefs = Store::open(prefs::default_path());
    let mut shell = Shell::new(App::new(prefs, Lang::system(), default_name(), notify));
    event_loop
        .run_app(&mut shell)
        .map_err(|e| format!("the window stopped: {e}"))?;
    shell.error.map_or(Ok(()), Err)
}

/// The user's login name, as the `view` program uses it.
pub fn default_name() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default()
}

struct Shell {
    app: App,
    ctx: egui::Context,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    egui: Option<egui_winit::State>,
    /// The window's state as egui sees it (full screen, focus, size).
    viewport: ViewportInfo,
    /// When egui asked to be drawn again, if not at once.
    repaint_at: Option<Instant>,
    /// The latest picture of each layer, uploaded on the next frame.
    pending: Pending,
    error: Option<String>,
}

/// The latest picture of each layer not yet uploaded to the GPU.
#[derive(Default)]
struct Pending {
    watch: Option<YuvFrame>,
    preview: Option<YuvFrame>,
}

impl Pending {
    fn slot(&mut self, layer: Layer) -> &mut Option<YuvFrame> {
        match layer {
            Layer::Watch => &mut self.watch,
            Layer::Preview => &mut self.preview,
        }
    }

    /// Keeps `frame` in place of any picture of `layer` still waiting.
    fn put(&mut self, layer: Layer, frame: YuvFrame) {
        *self.slot(layer) = Some(frame);
    }

    fn take(&mut self, layer: Layer) -> Option<YuvFrame> {
        self.slot(layer).take()
    }
}

impl Shell {
    fn new(app: App) -> Self {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        Self {
            app,
            ctx,
            window: None,
            gpu: None,
            egui: None,
            viewport: ViewportInfo::default(),
            repaint_at: None,
            pending: Pending::default(),
            error: None,
        }
    }

    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let attributes = Window::default_attributes()
            .with_title("v6cast")
            .with_window_icon(window_icon())
            .with_inner_size(LogicalSize::new(1100.0, 700.0))
            .with_min_inner_size(LogicalSize::new(800.0, 520.0));
        #[cfg(target_os = "linux")]
        let attributes = {
            // The same name for X11's window class.
            use winit::platform::wayland::WindowAttributesExtWayland;
            attributes.with_name(APP_ID, APP_ID)
        };
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|e| format!("cannot open a window: {e}"))?,
        );
        #[cfg(windows)]
        set_windows_icons(&window);
        let gpu = Gpu::new(window.clone())?;
        let egui = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(gpu.max_texture_side),
        );
        window.request_redraw();
        self.window = Some(window);
        self.gpu = Some(gpu);
        self.egui = Some(egui);
        Ok(())
    }

    /// Drops the egui state (with its clipboard), the surface and the window,
    /// in that order, while the display connection is still open.
    fn close(&mut self) {
        self.egui = None;
        self.gpu = None;
        self.window = None;
    }

    fn redraw(&mut self) {
        let (Some(window), Some(gpu), Some(egui)) = (&self.window, &mut self.gpu, &mut self.egui)
        else {
            return;
        };
        egui_winit::update_viewport_info(&mut self.viewport, &self.ctx, window, false);
        egui.egui_input_mut()
            .viewports
            .insert(ViewportId::ROOT, self.viewport.clone());
        let input = egui.take_egui_input(window);
        let app = &mut self.app;
        let mut output = self.ctx.run_ui(input, |ui| app.ui(ui));
        egui.handle_platform_output(window, output.platform_output);
        if let Some(viewport) = output.viewport_output.get_mut(&ViewportId::ROOT) {
            let mut actions = Vec::new();
            egui_winit::process_viewport_commands(
                &self.ctx,
                &mut self.viewport,
                std::mem::take(&mut viewport.commands),
                window,
                &mut actions,
            );
        }
        self.app.save_prefs();
        let (watch, preview) = self.app.take_video_reset();
        for (layer, reset) in [(Layer::Watch, watch), (Layer::Preview, preview)] {
            let resources = &mut gpu.renderer.callback_resources;
            if reset {
                // A picture still waiting is the previous session's.
                self.pending.take(layer);
                video::clear(resources, layer);
            } else if let Some(frame) = self.pending.take(layer) {
                video::upload(resources, layer, &frame);
            }
        }
        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        gpu.paint(
            window,
            &primitives,
            &mut output.textures_delta,
            output.pixels_per_point,
        );
        let delay = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .map_or(Duration::MAX, |v| v.repaint_delay);
        self.repaint_at = if delay.is_zero() {
            window.request_redraw();
            None
        } else {
            Instant::now().checked_add(delay)
        };
    }
}

impl ApplicationHandler<Wake> for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        if let Err(e) = self.open(event_loop) {
            self.error = Some(e);
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let (Some(window), Some(egui)) = (&self.window, &mut self.egui) else {
            return;
        };
        let response = egui.on_window_event(window, &event);
        match event {
            WindowEvent::CloseRequested => {
                self.close();
                self.app.shutdown();
                event_loop.exit();
                return;
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.resize(size);
                }
                window.request_redraw();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            #[cfg(windows)]
            WindowEvent::ScaleFactorChanged { .. } => set_windows_icons(window),
            _ => {}
        }
        if response.repaint {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, wake: Wake) {
        match wake {
            Wake::Picture(generation, picture) => {
                if !self.app.on_picture(generation, &picture) {
                    return;
                }
                self.pending.put(Layer::Watch, picture.frame);
            }
            Wake::Preview(generation, frame) => {
                if !self.app.on_preview(generation) {
                    return;
                }
                self.pending.put(Layer::Preview, frame);
            }
            Wake::Redraw => {}
        }
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.close();
        self.app.shutdown();
    }

    /// Moves the sessions on between frames too (a minimised window draws
    /// none), every [`TICK_EVERY`] at least while one runs.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.app.tick();
        let now = Instant::now();
        let mut wake = match self.repaint_at {
            Some(at) if at <= now => {
                self.repaint_at = None;
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
                None
            }
            other => other,
        };
        if self.app.ticks() {
            let tick = now + TICK_EVERY;
            wake = Some(wake.map_or(tick, |at| at.min(tick)));
        }
        event_loop.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}

/// The graphics APIs to try, in order. On Windows Direct3D 12 comes first:
/// some drivers switch a Vulkan window that covers the monitor to exclusive
/// full screen, a change of display mode that freezes the screen and the
/// mouse for a second or so, where DXGI goes full screen without one.
/// `WGPU_BACKEND` (`dx12`, `vulkan`, …) picks one instead.
fn backends() -> Vec<wgpu::Backends> {
    if let Some(chosen) = wgpu::Backends::from_env() {
        vec![chosen]
    } else if cfg!(windows) {
        vec![wgpu::Backends::DX12, wgpu::Backends::all()]
    } else {
        vec![wgpu::Backends::all()]
    }
}

/// The window's surface and the GPU that draws it, with the first of
/// [`backends`] that has one.
fn adapter_for(window: Arc<Window>) -> Result<(wgpu::Surface<'static>, wgpu::Adapter), String> {
    let mut failure = String::new();
    for backends in backends() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = match instance.create_surface(window.clone()) {
            Ok(surface) => surface,
            Err(e) => {
                failure = format!("cannot draw in the window: {e}");
                continue;
            }
        };
        match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            ..Default::default()
        })) {
            Ok(adapter) => return Ok((surface, adapter)),
            Err(e) => failure = format!("no GPU adapter for the window: {e}"),
        }
    }
    Err(failure)
}

struct Gpu {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: egui_wgpu::Renderer,
    max_texture_side: usize,
    /// The window changed size since the surface was last configured.
    stale: bool,
}

impl Gpu {
    fn new(window: Arc<Window>) -> Result<Self, String> {
        let size = window.inner_size();
        let (surface, adapter) = adapter_for(window)?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|e| format!("cannot open the GPU: {e}"))?;
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or("the window offers no surface format")?;
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or("the window cannot be drawn on by this GPU")?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::AutoVsync;
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);
        let mut renderer =
            egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());
        video::install(&mut renderer, &device, &queue, format);
        let max_texture_side = device.limits().max_texture_dimension_2d as usize;
        Ok(Self {
            surface,
            config,
            device,
            queue,
            renderer,
            max_texture_side,
            stale: false,
        })
    }

    /// Notes the new size. The surface is configured once, before the next
    /// frame: while the user drags the border the window gets many sizes per
    /// frame, and configuring the surface for each one makes the drag lag.
    fn resize(&mut self, size: PhysicalSize<u32>) {
        let (width, height) = (size.width.max(1), size.height.max(1));
        if (width, height) != (self.config.width, self.config.height) {
            self.config.width = width;
            self.config.height = height;
            self.stale = true;
        }
    }

    fn paint(
        &mut self,
        window: &Window,
        primitives: &[egui::ClippedPrimitive],
        textures: &mut egui::TexturesDelta,
        pixels_per_point: f32,
    ) {
        for (id, deltas) in &textures.set {
            for delta in deltas {
                self.renderer
                    .update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        if std::mem::take(&mut self.stale) {
            self.surface.configure(&self.device, &self.config);
        }
        let mut suboptimal = false;
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => Some(t),
            wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                // Drawn this time, configured again below for the next.
                suboptimal = true;
                Some(t)
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                None
            }
            // Minimised, busy or a validation error: skip this frame.
            _ => None,
        };
        if let Some(frame) = frame {
            let view = frame.texture.create_view(&Default::default());
            let screen = egui_wgpu::ScreenDescriptor {
                size_in_pixels: [self.config.width, self.config.height],
                pixels_per_point,
            };
            let mut encoder = self.device.create_command_encoder(&Default::default());
            let mut commands = self.renderer.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                primitives,
                &screen,
            );
            {
                let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("v6cast ui"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(color(theme::MAIN)),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                let mut pass = pass.forget_lifetime();
                self.renderer.render(&mut pass, primitives, &screen);
            }
            commands.push(encoder.finish());
            self.queue.submit(commands);
            // On Wayland, lets winit pace the next redraw to the compositor.
            window.pre_present_notify();
            self.queue.present(frame);
            if suboptimal {
                self.surface.configure(&self.device, &self.config);
            }
        } else {
            // Hands what was written for this frame to the GPU, which frees
            // its copies in memory: they would pile up frame after frame.
            self.queue.submit([]);
        }
        for id in &textures.free {
            self.renderer.free_texture(id);
        }
        // Applied (or, for a skipped frame, uploaded and freed all the same).
        textures.clear();
    }
}

/// [`ICON_PNG`] as a window icon.
fn window_icon() -> Option<Icon> {
    let (rgba, width, height) = decode_rgba(ICON_PNG)?;
    Icon::from_rgba(rgba, width, height).ok()
}

/// The pixels and size of an 8-bit RGBA PNG.
fn decode_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    if (info.color_type, info.bit_depth) != (png::ColorType::Rgba, png::BitDepth::Eight) {
        return None;
    }
    pixels.truncate(info.buffer_size());
    Some((pixels, info.width, info.height))
}

/// Gives the window the icons of `v6cast.exe`'s resources at the sizes of its
/// display's scale (16 and 32 px at 100 %), so Windows shows the drawing
/// made for that size rather than a shrunken larger one. Without the
/// resources, the window keeps [`window_icon`].
#[cfg(windows)]
fn set_windows_icons(window: &Window) {
    use winit::platform::windows::{IconExtWindows, WindowExtWindows};
    let side = |points: f64| {
        let pixels = (points * window.scale_factor()).round() as u32;
        PhysicalSize::new(pixels, pixels)
    };
    // Ordinal 1: the icon of the resource script `build.rs` writes.
    if let Ok(small) = Icon::from_resource(1, Some(side(16.0))) {
        window.set_window_icon(Some(small));
    }
    let big = Icon::from_resource(1, Some(side(32.0))).ok();
    window.set_taskbar_icon(big.or_else(window_icon));
}

/// A gamma-encoded colour as the clear colour of a non-sRGB target.
fn color(c: egui::Color32) -> wgpu::Color {
    let [r, g, b, a] = c.to_array();
    let f = |v: u8| f64::from(v) / 255.0;
    wgpu::Color {
        r: f(r),
        g: f(g),
        b: f(b),
        a: f(a),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_icon_is_a_64_px_picture() {
        let (pixels, width, height) = decode_rgba(ICON_PNG).unwrap();
        assert_eq!((width, height), (64, 64));
        assert_eq!(pixels.len(), 64 * 64 * 4);
        // Clear corners (the rounding), an opaque middle.
        assert_eq!(pixels[3], 0);
        assert_eq!(pixels[(32 * 64 + 32) * 4 + 3], 255);
        assert!(window_icon().is_some());
    }

    #[test]
    fn a_picture_that_is_not_rgba_is_refused() {
        assert!(decode_rgba(b"not a picture").is_none());
        // A 1 x 1 grey PNG.
        let mut grey = Vec::new();
        let mut encoder = png::Encoder::new(&mut grey, 1, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[128])
            .unwrap();
        assert!(decode_rgba(&grey).is_none());
    }
}
