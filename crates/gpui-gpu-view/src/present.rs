//! How a viewport's frames reach the screen, and the shell every viewport
//! shares.
//!
//! GPUI's `Element::paint` only records primitives; it never hands out a
//! render pass. So a viewport renders with wgpu itself and gives GPUI the
//! result in whatever form the platform can take:
//!
//! * **Web** (`Presenter::Texture`): GPUI's renderer *is* wgpu. The viewport
//!   renders during paint into a `WgpuDynamicTexture` on GPUI's own device and
//!   paints it as a sprite, so it joins GPUI's painter order like any element.
//! * **Windows** (`Presenter::Native`): GPUI renders with Direct3D 11. The
//!   viewport gets a native surface in GPUI's window composition — a
//!   DirectComposition visual between GPUI's base content and its overlays
//!   (menus, popovers, dialogs, anything `deferred`) — and presents a DX12
//!   swap chain of its own there. Frames never leave the GPU, and input-driven
//!   frames are presented without a GPUI frame at all.
//! * **Elsewhere, or if composition fails** (`Presenter::Readback`): render
//!   offscreen, read the pixels back and paint them as an image.
//!
//! [`Viewport`] wraps a presenter with what every viewport needs — the dirty
//! flag and input routing — so a renderer only supplies its
//! [`ViewportContent`]: what the input does to its camera, and what it draws
//! into a color view in [`Gpu::target_format`].
//!
//! Ported from `workbench-ui/src/gpu_view/present.rs`; the nanobot harness's
//! copy was the same code with a different input model.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
#[cfg(not(target_family = "wasm"))]
use std::sync::Arc;

use anyhow::Result;
use gpui::{
    AnyElement, App, Bounds, DispatchPhase, Element, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta, ScrollEvent, Style, Window,
};

pub use gpu_readback::ReadbackTarget;

#[cfg(not(target_family = "wasm"))]
use crate::clamped_device_size;
use crate::pointer_capture::PointerCapture;
use crate::{shared_gpu, Gpu, ViewportInput};

/// Offscreen targets (texture and readback paths) are capped at this many
/// device pixels per side.
const MAX_OFFSCREEN: u32 = 4096;

/// What a viewport shows. [`Viewport`] does the rest.
pub trait ViewportContent: 'static {
    /// Pointer or wheel input over the viewport. True when the view changed
    /// and needs a new frame.
    fn input(&mut self, input: ViewportInput) -> bool;
    /// Renders a frame into `view` ([`Gpu::target_format`], `size` in device
    /// pixels) on the [`shared_gpu`] device, submitting before it returns.
    fn draw(&mut self, gpu: &Gpu, view: &wgpu::TextureView, size: (u32, u32));
}

/// Default wheel travel for one `ScrollDelta::Lines` unit, in pixels.
///
/// A line is an inexact platform unit; the slot converts it to pixels so a
/// renderer sees one number. The default matches a wheel notch on Windows
/// (three lines at the OS default, `WHEEL_DELTA` = 120). A product with a
/// different feel calls [`set_wheel_line_pixels`] before the first viewport
/// paints.
pub const DEFAULT_WHEEL_LINE_PIXELS: f32 = 40.0;

thread_local! {
    static WHEEL_LINE_PIXELS: std::cell::Cell<f32> =
        const { std::cell::Cell::new(DEFAULT_WHEEL_LINE_PIXELS) };
}

/// Overrides the line→pixel wheel factor for this thread (the gpui thread).
/// Takes effect for wheel events after the call; the default is
/// [`DEFAULT_WHEEL_LINE_PIXELS`].
pub fn set_wheel_line_pixels(pixels: f32) {
    WHEEL_LINE_PIXELS.with(|cell| cell.set(pixels));
}

fn wheel_line_pixels() -> f32 {
    WHEEL_LINE_PIXELS.with(std::cell::Cell::get)
}

/// Wheel travel in pixels; a line counts like a wheel notch.
pub fn scroll_pixels(delta: ScrollDelta) -> f32 {
    match delta {
        ScrollDelta::Pixels(p) => f32::from(p.y),
        ScrollDelta::Lines(p) => p.y * wheel_line_pixels(),
    }
}

/// Two-axis wheel / trackpad travel in logical pixels plus whether the
/// event came from a precise device (trackpad / touch).
fn scroll_pixels_xy(delta: ScrollDelta) -> (f32, f32, bool) {
    let precise = delta.precise();
    match delta {
        ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y), precise),
        ScrollDelta::Lines(p) => (
            p.x * wheel_line_pixels(),
            p.y * wheel_line_pixels(),
            precise,
        ),
    }
}

/// Pointer position relative to the viewport's top-left corner.
fn local_point(position: gpui::Point<Pixels>, origin: gpui::Point<Pixels>) -> gpui::Point<Pixels> {
    gpui::Point {
        x: position.x - origin.x,
        y: position.y - origin.y,
    }
}

/// Raw GPU-input payload for one pointer event at a viewport-local point.
/// `button` is the button held after the event (None for a release or a plain
/// hover).
fn pointer_input_local(
    button: Option<MouseButton>,
    local: gpui::Point<Pixels>,
    modifiers: gpui::Modifiers,
    scale_factor: f32,
) -> ViewportInput {
    ViewportInput {
        mouse_pos: Some(local),
        mouse_down: button == Some(MouseButton::Left),
        middle_down: button == Some(MouseButton::Middle),
        right_down: button == Some(MouseButton::Right),
        shift: modifiers.shift,
        ctrl: modifiers.control,
        alt: modifiers.alt,
        scale_factor,
        scroll: None,
        scroll_x: 0.0,
        scroll_precise: false,
        pinch: None,
    }
}

/// Raw GPU-input payload for one pointer event in window coordinates.
fn pointer_input(
    button: Option<MouseButton>,
    position: gpui::Point<Pixels>,
    origin: gpui::Point<Pixels>,
    modifiers: gpui::Modifiers,
    scale_factor: f32,
) -> ViewportInput {
    pointer_input_local(button, local_point(position, origin), modifiers, scale_factor)
}

/// A drag locks the pointer once it reaches the window edge (within two
/// logical pixels, matching the web client's pointer-lock threshold).
const WINDOW_EDGE_MARGIN_PX: f32 = 2.0;

fn pointer_at_edge(x: f32, y: f32, width: f32, height: f32) -> bool {
    x <= WINDOW_EDGE_MARGIN_PX
        || y <= WINDOW_EDGE_MARGIN_PX
        || x >= width - WINDOW_EDGE_MARGIN_PX
        || y >= height - WINDOW_EDGE_MARGIN_PX
}

fn at_window_edge(position: gpui::Point<Pixels>, window: &Window) -> bool {
    let size = window.viewport_size();
    pointer_at_edge(
        position.x.into(),
        position.y.into(),
        size.width.into(),
        size.height.into(),
    )
}

fn advance_virtual_pointer(
    position: gpui::Point<Pixels>,
    delta: (f32, f32),
) -> gpui::Point<Pixels> {
    gpui::Point::new(
        position.x + gpui::px(delta.0),
        position.y + gpui::px(delta.1),
    )
}

thread_local! {
    /// See [`suspend_viewport_input`].
    static INPUT_SUSPENDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While suspended, no viewport takes pointer or wheel input, and over a
/// native surface the events go to GPUI's own listeners instead.
///
/// The shell turns this on for the length of a divider drag: the pointer
/// crosses the viewport while a neighbouring region is resized, and on Windows
/// the native surface would otherwise swallow the moves and the release, so
/// the drag would stall at the viewport's edge. Turn it off when the drag ends.
pub fn suspend_viewport_input(suspended: bool) {
    INPUT_SUSPENDED.with(|flag| flag.set(suspended));
}

fn input_suspended() -> bool {
    INPUT_SUSPENDED.with(std::cell::Cell::get)
}

/// What a native surface calls back into outside GPUI's frames.
trait ViewportOwner {
    /// True when the view changed and needs a new frame.
    fn feed(&mut self, input: ViewportInput) -> bool;
    /// Renders a frame now.
    #[cfg(target_os = "windows")]
    fn redraw_native(&mut self);
}

/// A viewport: its content, how its frames reach the screen, and its input.
///
/// A renderer keeps one per view in an `Rc<RefCell<_>>` and mounts it with
/// [`viewport_element`].
pub struct Viewport<C> {
    /// The renderer's own state.
    pub content: C,
    /// Chosen at the first prepaint that has a device.
    presenter: Option<Presenter>,
    dirty: bool,
    /// A button press began over the viewport and has not been released.
    pressed: bool,
    /// Relative pointer capture after a drag reaches the window edge.
    capture: PointerCapture,
    /// Viewport-local virtual pointer position while `capture` is active.
    capture_pos: Option<gpui::Point<Pixels>>,
}

impl<C: ViewportContent> Viewport<C> {
    pub fn new(content: C) -> Self {
        Self {
            content,
            presenter: None,
            dirty: true,
            pressed: false,
            capture: PointerCapture::new(),
            capture_pos: None,
        }
    }

    /// End any relative pointer capture and restore the cursor/association.
    fn end_capture(&mut self) {
        self.capture.end();
        self.capture_pos = None;
    }

    /// The content changed (a new scene, say): the next paint renders a new
    /// frame.
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Prepaint: pick the way to the screen on first use and place a native
    /// surface where GPUI laid the element out (this must run in prepaint,
    /// which is what stacks the surface with its host). Returns the element's
    /// hitbox.
    pub fn prepaint(
        this: &Rc<RefCell<Self>>,
        gpu: &Rc<Gpu>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        let weak = Rc::downgrade(this);
        let owner: Weak<RefCell<dyn ViewportOwner>> = weak;
        let mut guard = this.borrow_mut();
        let viewport = &mut *guard;
        let presenter = viewport
            .presenter
            .get_or_insert_with(|| Presenter::new(gpu, owner, window, cx));
        if presenter.place(bounds, window.scale_factor()) {
            viewport.dirty = true;
        }
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    /// Paint: render if needed and show the frame. False when there is
    /// nothing to show (no device yet, or rendering failed): the caller
    /// paints its fallback.
    pub fn paint(
        this: &Rc<RefCell<Self>>,
        id: &GlobalElementId,
        bounds: Bounds<Pixels>,
        hitbox: &Hitbox,
        window: &mut Window,
    ) -> bool {
        let native_input = {
            let mut guard = this.borrow_mut();
            let Self {
                content,
                presenter,
                dirty,
                ..
            } = &mut *guard;
            let Some(presenter) = presenter else {
                return false;
            };
            let dirty = std::mem::take(dirty);
            let gpu = presenter.gpu().clone();
            let mut draw = |view: &wgpu::TextureView, size| content.draw(&gpu, view, size);
            if let Err(error) = presenter.paint(id, bounds, dirty, window, &mut draw) {
                log::error!("{error:#}");
                return false;
            }
            presenter.native_input()
        };
        // Over a native surface GPUI skips the bubble phase; input arrives
        // through the surface instead.
        if !native_input {
            listen_pointer(window, hitbox, this.clone());
        }
        true
    }
}

impl<C: ViewportContent> ViewportOwner for Viewport<C> {
    fn feed(&mut self, input: ViewportInput) -> bool {
        if input_suspended() {
            return false;
        }
        let changed = self.content.input(input);
        self.dirty |= changed;
        changed
    }

    #[cfg(target_os = "windows")]
    fn redraw_native(&mut self) {
        let Self {
            content,
            presenter,
            dirty,
            ..
        } = self;
        if let Some(presenter) = presenter {
            let gpu = presenter.gpu().clone();
            presenter.redraw_native(&mut |view, size| content.draw(&gpu, view, size));
            *dirty = false;
        }
    }
}

/// The layout every viewport element asks for: full size. An auto-sized
/// custom element gets zero height in a flex container and paints nothing.
pub fn full_size_layout(window: &mut Window, cx: &mut App) -> LayoutId {
    let style = Style {
        size: gpui::Size::full(),
        ..Default::default()
    };
    window.request_layout(style, [], cx)
}

/// Feeds a viewport's pointer input from ordinary GPUI listeners (the texture
/// and readback paths), asking the hosting view for a new frame when the view
/// changed. Registered during paint, as GPUI clears listeners every frame.
fn listen_pointer<C: ViewportContent>(
    window: &mut Window,
    hitbox: &Hitbox,
    viewport: Rc<RefCell<Viewport<C>>>,
) {
    let view = window.current_view();
    let origin = hitbox.bounds.origin;
    let pointer_inside = Rc::new(std::cell::Cell::new(false));
    window.on_mouse_event({
        let (viewport, hitbox) = (viewport.clone(), hitbox.clone());
        move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                window.capture_pointer(hitbox.id);
                let mut viewport = viewport.borrow_mut();
                viewport.end_capture();
                viewport.pressed = true;
                if viewport.feed(pointer_input(
                    Some(event.button),
                    event.position,
                    origin,
                    event.modifiers,
                    window.scale_factor(),
                )) {
                    cx.notify(view);
                }
            }
        }
    });
    window.on_mouse_event({
        let (viewport, hitbox) = (viewport.clone(), hitbox.clone());
        let pointer_inside = pointer_inside.clone();
        move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            let mut viewport = viewport.borrow_mut();
            // A drag that began here keeps feeding the viewport wherever the
            // pointer goes; otherwise only moves over it count.
            let dragging = viewport.pressed && event.pressed_button.is_some();
            if !dragging {
                // The release happened elsewhere (or capture ended): restore
                // the cursor/association before handling hover.
                if viewport.pressed || viewport.capture.is_active() {
                    viewport.end_capture();
                }
                viewport.pressed = false;
            }
            let hovered = hitbox.is_hovered(window);
            if !dragging && !hovered {
                if pointer_inside.replace(false) {
                    // The pointer left the viewport: let the content drop its
                    // hover feedback (`mouse_pos: None`).
                    let mut input = ViewportInput::default();
                    input.scale_factor = window.scale_factor();
                    if viewport.feed(input) {
                        cx.notify(view);
                    }
                }
                return;
            }
            pointer_inside.set(true);
            let button = if dragging { event.pressed_button } else { None };
            let local = if dragging && viewport.capture.is_active() {
                // Locked drag: feed a virtual pointer that accumulates the
                // detach-mode relative deltas, so the orbit never stops at the
                // physical screen edge.
                let (dx, dy) = viewport.capture.take_delta().unwrap_or((0.0, 0.0));
                if dx == 0.0 && dy == 0.0 {
                    return;
                }
                let previous = viewport
                    .capture_pos
                    .unwrap_or_else(|| local_point(event.position, origin));
                let next = advance_virtual_pointer(previous, (dx, dy));
                viewport.capture_pos = Some(next);
                next
            } else {
                let local = local_point(event.position, origin);
                if dragging
                    && at_window_edge(event.position, window)
                    && viewport.capture.begin()
                {
                    viewport.capture_pos = Some(local);
                }
                local
            };
            if viewport.feed(pointer_input_local(
                button,
                local,
                event.modifiers,
                window.scale_factor(),
            )) {
                cx.notify(view);
            }
        }
    });
    window.on_mouse_event({
        let viewport = viewport.clone();
        move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let mut viewport = viewport.borrow_mut();
                let was_pressed = std::mem::take(&mut viewport.pressed);
                let local = if viewport.capture.is_active() {
                    // Flush any relative movement recorded before the release.
                    let (dx, dy) = viewport.capture.take_delta().unwrap_or((0.0, 0.0));
                    let previous = viewport
                        .capture_pos
                        .unwrap_or_else(|| local_point(event.position, origin));
                    let next = advance_virtual_pointer(previous, (dx, dy));
                    viewport.end_capture();
                    next
                } else {
                    local_point(event.position, origin)
                };
                if was_pressed
                    && viewport.feed(pointer_input_local(
                        None,
                        local,
                        event.modifiers,
                        window.scale_factor(),
                    ))
                {
                    cx.notify(view);
                }
            }
        }
    });
    let scroll_hitbox = hitbox.clone();
    let scroll_viewport = viewport.clone();
    window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
        if phase == DispatchPhase::Bubble && scroll_hitbox.is_hovered(window) {
            let (scroll_x, scroll, precise) = scroll_pixels_xy(event.delta);
            let mut input = pointer_input(
                None,
                event.position,
                origin,
                event.modifiers,
                window.scale_factor(),
            );
            input.scroll = Some(scroll);
            input.scroll_x = scroll_x;
            input.scroll_precise = precise;
            if scroll_viewport.borrow_mut().feed(input) {
                cx.notify(view);
            }
        }
    });
    let exit_hitbox = hitbox.clone();
    let hitbox = hitbox.clone();
    let pinch_viewport = viewport.clone();
    window.on_mouse_event(move |event: &gpui::PinchEvent, phase, window, cx| {
        if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
            let mut input = pointer_input(
                None,
                event.position,
                origin,
                event.modifiers,
                window.scale_factor(),
            );
            input.pinch = Some(1.0 + event.delta);
            if pinch_viewport.borrow_mut().feed(input) {
                cx.notify(view);
            }
        }
    });
    // Pointer exit: tell the content the pointer left so hover highlight and
    // hover tint do not stay stuck after moving out to a panel or the window
    // edge. The content sees `mouse_pos: None`.
    let exit_viewport = viewport;
    window.on_mouse_event(move |event: &gpui::MouseExitEvent, phase, window, cx| {
        if phase != DispatchPhase::Bubble || exit_hitbox.bounds.contains(&event.position) {
            return;
        }
        if exit_viewport.borrow().capture.is_active() {
            return;
        }
        pointer_inside.set(false);
        let mut input = ViewportInput::default();
        input.scale_factor = window.scale_factor();
        if exit_viewport.borrow_mut().feed(input) {
            cx.notify(view);
        }
    });
}

// ---------------------------------------------------------------------------
// The element.

/// The gpui element of a [`Viewport`]: full size, placed in prepaint, drawn in
/// paint. This is what a renderer returns from `ViewportSlot::element`.
pub fn viewport_element<C: ViewportContent>(viewport: &Rc<RefCell<Viewport<C>>>) -> AnyElement {
    ViewportElement {
        viewport: viewport.clone(),
    }
    .into_any_element()
}

struct ViewportElement<C> {
    viewport: Rc<RefCell<Viewport<C>>>,
}

impl<C: ViewportContent> IntoElement for ViewportElement<C> {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl<C: ViewportContent> Element for ViewportElement<C> {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        // Element state keeps a native surface's liveness token.
        Some("gpui-gpu-view-viewport".into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (full_size_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        match shared_gpu(window) {
            Some(gpu) => Viewport::prepaint(&self.viewport, &gpu, bounds, window, cx),
            // No device (yet): nothing is shown, and a later frame retries.
            None => window.insert_hitbox(bounds, HitboxBehavior::Normal),
        }
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let id = id.expect("the element has an id");
        Viewport::paint(&self.viewport, id, bounds, hitbox, window);
    }
}

// ---------------------------------------------------------------------------
// Presenters.

/// One viewport's way to the screen. See the module docs.
enum Presenter {
    #[cfg(target_family = "wasm")]
    Texture(texture::TexturePresenter),
    #[cfg(target_os = "windows")]
    Native(native::NativePresenter),
    #[cfg(not(target_family = "wasm"))]
    Readback(ReadbackPresenter),
}

#[allow(unused_variables)]
impl Presenter {
    fn new(
        gpu: &Rc<Gpu>,
        owner: Weak<RefCell<dyn ViewportOwner>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        #[cfg(target_family = "wasm")]
        let presenter = Self::Texture(texture::TexturePresenter::new(gpu.clone()));
        #[cfg(target_os = "windows")]
        let presenter = match native::NativePresenter::new(gpu.clone(), owner, window, cx) {
            Ok(presenter) => Self::Native(presenter),
            Err(error) => {
                log::warn!(
                    "window composition unavailable, reading frames back instead: {error:#}"
                );
                Self::Readback(ReadbackPresenter::new(gpu.clone()))
            }
        };
        #[cfg(not(any(target_family = "wasm", target_os = "windows")))]
        let presenter = Self::Readback(ReadbackPresenter::new(gpu.clone()));
        presenter
    }

    fn gpu(&self) -> &Rc<Gpu> {
        match self {
            #[cfg(target_family = "wasm")]
            Self::Texture(presenter) => presenter.gpu(),
            #[cfg(target_os = "windows")]
            Self::Native(presenter) => presenter.gpu(),
            #[cfg(not(target_family = "wasm"))]
            Self::Readback(presenter) => &presenter.gpu,
        }
    }

    /// Whether pointer input arrives through a native surface rather than
    /// GPUI listeners.
    fn native_input(&self) -> bool {
        match self {
            #[cfg(target_os = "windows")]
            Self::Native(_) => true,
            _ => false,
        }
    }

    /// Places a native surface; true when it was resized and needs a frame.
    fn place(&mut self, bounds: Bounds<Pixels>, scale: f32) -> bool {
        match self {
            #[cfg(target_os = "windows")]
            Self::Native(presenter) => presenter.place(bounds, scale).unwrap_or_else(|error| {
                log::error!("placing the native surface: {error:#}");
                false
            }),
            _ => false,
        }
    }

    /// Renders a frame if `dirty` (or the target had to change) and shows the
    /// current one.
    fn paint(
        &mut self,
        id: &GlobalElementId,
        bounds: Bounds<Pixels>,
        dirty: bool,
        window: &mut Window,
        draw: &mut dyn FnMut(&wgpu::TextureView, (u32, u32)),
    ) -> Result<()> {
        match self {
            #[cfg(target_family = "wasm")]
            Self::Texture(presenter) => presenter.paint(bounds, dirty, window, draw),
            #[cfg(target_os = "windows")]
            Self::Native(presenter) => {
                presenter.paint(id, dirty, window, draw);
                Ok(())
            }
            #[cfg(not(target_family = "wasm"))]
            Self::Readback(presenter) => presenter.paint(bounds, dirty, window, draw),
        }
    }

    /// Native surfaces render outside GPUI's frames too.
    #[cfg(target_os = "windows")]
    fn redraw_native(&mut self, draw: &mut dyn FnMut(&wgpu::TextureView, (u32, u32))) {
        if let Self::Native(presenter) = self {
            presenter.render(draw);
        }
    }
}

// ---------------------------------------------------------------------------
// Readback: offscreen render, CPU readback, `paint_image`.

/// Renders offscreen and paints the pixels as an image. Every desktop can do
/// this; it costs a GPU→CPU copy and an atlas upload per frame.
#[cfg(not(target_family = "wasm"))]
struct ReadbackPresenter {
    gpu: Rc<Gpu>,
    target: Option<ReadbackTarget>,
    image: Option<Arc<gpui::RenderImage>>,
}

#[cfg(not(target_family = "wasm"))]
impl ReadbackPresenter {
    fn new(gpu: Rc<Gpu>) -> Self {
        Self {
            gpu,
            target: None,
            image: None,
        }
    }

    fn paint(
        &mut self,
        bounds: Bounds<Pixels>,
        dirty: bool,
        window: &mut Window,
        draw: &mut dyn FnMut(&wgpu::TextureView, (u32, u32)),
    ) -> Result<()> {
        let gpu = &self.gpu;
        let size = clamped_device_size(
            &bounds,
            window.scale_factor(),
            gpu.max_texture.min(MAX_OFFSCREEN),
        );
        let resized = self.target.as_ref().is_none_or(|t| t.size() != size);
        if resized {
            self.target = Some(ReadbackTarget::new(
                &gpu.device,
                gpu.target_format,
                size.0,
                size.1,
            ));
        }
        if resized || dirty || self.image.is_none() {
            let target = self.target.as_ref().expect("allocated above");
            draw(target.view(), size);
            let bytes = target
                .read(&gpu.device, &gpu.queue)
                .ok_or_else(|| anyhow::anyhow!("reading the frame back failed"))?;
            let frame = image::Frame::new(
                image::ImageBuffer::from_raw(size.0, size.1, bytes)
                    .ok_or_else(|| anyhow::anyhow!("readback size mismatch"))?,
            );
            let image = Arc::new(gpui::RenderImage::new(vec![frame]));
            // Each frame is a new image; drop the last one from the sprite
            // atlas, or every frame would stay there.
            if let Some(previous) = self.image.replace(image) {
                window.drop_image(previous).ok();
            }
        }
        let image = self.image.clone().expect("rendered above");
        window.paint_image(bounds, bounds, gpui::Corners::all(gpui::px(0.)), image, 0, false)
    }
}

// ---------------------------------------------------------------------------
// Web: a dynamic texture on GPUI's device.

#[cfg(target_family = "wasm")]
mod texture {
    use std::rc::Rc;

    use anyhow::Result;
    use gpui::{Bounds, DevicePixels, Pixels, Window, size};
    use gpui_wgpu::WgpuDynamicTexture;

    use super::{Gpu, MAX_OFFSCREEN};
    use crate::clamped_device_size;

    /// Renders during paint into a texture GPUI samples as a sprite.
    pub(super) struct TexturePresenter {
        gpu: Rc<Gpu>,
        texture: Option<(WgpuDynamicTexture, (u32, u32))>,
    }

    impl TexturePresenter {
        pub(super) fn new(gpu: Rc<Gpu>) -> Self {
            Self { gpu, texture: None }
        }

        pub(super) fn gpu(&self) -> &Rc<Gpu> {
            &self.gpu
        }

        pub(super) fn paint(
            &mut self,
            bounds: Bounds<Pixels>,
            dirty: bool,
            window: &mut Window,
            draw: &mut dyn FnMut(&wgpu::TextureView, (u32, u32)),
        ) -> Result<()> {
            let max = self.gpu.max_texture.min(MAX_OFFSCREEN);
            let target = clamped_device_size(&bounds, window.scale_factor(), max);
            let resized = self
                .texture
                .as_ref()
                .is_none_or(|(_, allocated)| *allocated != target);
            if resized {
                let texture = self.gpu.context.create_dynamic_texture(size(
                    DevicePixels(target.0 as i32),
                    DevicePixels(target.1 as i32),
                ))?;
                self.texture = Some((texture, target));
            }
            let (texture, _) = self.texture.as_ref().expect("allocated above");
            if resized || dirty {
                // Submits on GPUI's queue before GPUI's own submission samples
                // the texture, so no wait or copy is needed.
                texture.render(window, |view| {
                    draw(view, target);
                    Ok(())
                })?;
            }
            texture.paint(window, bounds)
        }
    }
}

// ---------------------------------------------------------------------------
// Windows: a DX12 swap chain on a DirectComposition visual.

#[cfg(target_os = "windows")]
mod native {
    use std::cell::{Cell, RefCell};
    use std::rc::{Rc, Weak};
    use std::time::{Duration, Instant};

    use anyhow::{Context as _, Result, anyhow};
    use gpui::{
        App, BackgroundExecutor, Bounds, DevicePixels, DispatchEventResult, ForegroundExecutor,
        GlobalElementId, Pixels, PlatformInput, Point, Window, WindowCompositionSurface, WindowId,
    };
    use windows::Win32::Graphics::DirectComposition::IDCompositionVisual;
    use windows::core::{IUnknown, Interface as _};

    use super::{Gpu, ViewportOwner, pointer_input, scroll_pixels_xy};

    /// Input-driven frames are paced to about this interval. A mouse posts
    /// events far faster than a display shows frames, and Mailbox presents
    /// never block to slow that down.
    const FRAME_INTERVAL: Duration = Duration::from_micros(8_333);

    thread_local! {
        /// Native surfaces of closed viewports, by window. gpui-fast cannot
        /// remove a surface on Windows (`remove_surface` hides it first, and
        /// hiding casts the visual to `IDCompositionVisual3`, which visuals
        /// of its `DCompositionCreateDevice` device don't implement:
        /// E_NOINTERFACE), so they are parked off screen and reused.
        static SPARE: RefCell<Vec<(WindowId, WindowCompositionSurface)>> =
            const { RefCell::new(Vec::new()) };
    }

    /// Whether this thread's locals are being torn down: at process exit the
    /// application can be dropped by thread-local destructors. Those run in
    /// reverse order of registration, and [`SPARE`] registers only when the
    /// first native surface is made — after every thread local that can own
    /// one — so it is gone by then. There is no window left to hide anything
    /// in, and touching a destroyed thread local would abort the process.
    fn tearing_down() -> bool {
        SPARE.try_with(|_| ()).is_err()
    }

    /// The surface's GPUI side and its swap chain, shared with the input
    /// handler, the redraw task and the frame-liveness tokens.
    struct Shared {
        gpu: Rc<Gpu>,
        window: WindowId,
        surface: WindowCompositionSurface,
        swap_chain: wgpu::Surface<'static>,
        config: RefCell<wgpu::SurfaceConfiguration>,
        /// Configured since the last present: GPUI must commit its
        /// DirectComposition device after the next one, as wgpu sets the
        /// swap chain as the visual's content but cannot commit a device it
        /// doesn't own.
        needs_commit: Cell<bool>,
        /// Whether the surface has its bounds (rather than empty ones).
        shown: Cell<bool>,
        /// Liveness tokens held by frames that include the element.
        live: Cell<usize>,
        /// A redraw task is queued.
        redraw_queued: Cell<bool>,
        last_present: Cell<Instant>,
        owner: Weak<RefCell<dyn ViewportOwner>>,
        executor: ForegroundExecutor,
        timers: BackgroundExecutor,
        /// The surface's top-left in window logical pixels and the window's
        /// scale factor: input events arrive in window coordinates.
        origin: Cell<Point<Pixels>>,
        scale_factor: Cell<f32>,
    }

    impl Shared {
        /// Hides the surface: GPUI neither shows nor routes input to empty
        /// bounds. (`set_visible` fails on Windows; see [`SPARE`].)
        fn hide(&self) {
            if self.shown.replace(false) {
                let hidden = self
                    .surface
                    .platform_surface()
                    .and_then(|surface| surface.set_bounds(Bounds::default()));
                if let Err(error) = hidden {
                    log::error!("hiding the native surface: {error:#}");
                }
            }
        }

        /// Makes GPUI commit its composition device. Setting the parent origin
        /// is the public call that commits even when nothing changed (an
        /// implementation detail of gpui-fast's Windows backend).
        fn commit(&self) {
            let committed = self
                .surface
                .platform_surface()
                .and_then(|surface| surface.set_parent_origin(Point::default()));
            if let Err(error) = committed {
                log::error!("committing the composition: {error:#}");
            }
        }

        /// Renders the owner's next frame, at most one per [`FRAME_INTERVAL`].
        fn queue_redraw(self: &Rc<Self>) {
            if self.redraw_queued.replace(true) {
                return;
            }
            let wait = FRAME_INTERVAL.saturating_sub(self.last_present.get().elapsed());
            let timer = self.timers.timer(wait);
            let shared = Rc::downgrade(self);
            self.executor
                .spawn(async move {
                    timer.await;
                    let Some(shared) = shared.upgrade() else {
                        return;
                    };
                    shared.redraw_queued.set(false);
                    if let Some(owner) = shared.owner.upgrade() {
                        owner.borrow_mut().redraw_native();
                    }
                })
                .detach();
        }

        /// Renders and presents one frame.
        fn render(&self, draw: &mut dyn FnMut(&wgpu::TextureView, (u32, u32))) {
            if !self.shown.get() {
                return;
            }
            let config = self.config.borrow();
            let frame = match self.swap_chain.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    self.swap_chain.configure(&self.gpu.device, &config);
                    self.needs_commit.set(true);
                    return;
                }
                // Occluded or timed out: the next change draws again.
                _ => return,
            };
            let view = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            draw(&view, (config.width, config.height));
            self.gpu.queue.present(frame);
            self.last_present.set(Instant::now());
            if self.needs_commit.replace(false) {
                self.commit();
            }
        }
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            if tearing_down() {
                return;
            }
            self.hide();
            let spare = (self.window, self.surface.clone());
            let _ = SPARE.try_with(|pool| pool.borrow_mut().push(spare));
        }
    }

    /// Kept as the painted element's state, which GPUI keeps for exactly as
    /// long as a frame includes the element: a frame that reuses a retained
    /// view carries it along, and the frame that replaces the last one
    /// including the element drops it. When the last token goes, the element
    /// is gone from the screen (its session was switched away, its panel
    /// closed) and the surface, which GPUI would otherwise leave where it
    /// was, is hidden.
    struct LiveToken(Rc<Shared>);

    impl LiveToken {
        fn new(shared: &Rc<Shared>) -> Self {
            shared.live.set(shared.live.get() + 1);
            Self(shared.clone())
        }
    }

    impl Drop for LiveToken {
        fn drop(&mut self) {
            let live = self.0.live.get() - 1;
            self.0.live.set(live);
            if live == 0 && !tearing_down() {
                // Dropped while GPUI finishes a frame: act once it is done.
                let shared = Rc::downgrade(&self.0);
                self.0
                    .executor
                    .spawn(async move {
                        if let Some(shared) = shared.upgrade() {
                            if shared.live.get() == 0 {
                                shared.hide();
                            }
                        }
                    })
                    .detach();
            }
        }
    }

    pub(super) struct NativePresenter {
        shared: Rc<Shared>,
    }

    impl NativePresenter {
        pub(super) fn new(
            gpu: Rc<Gpu>,
            owner: Weak<RefCell<dyn ViewportOwner>>,
            window: &mut Window,
            cx: &mut App,
        ) -> Result<Self> {
            let window_id = window.window_handle().window_id();
            let composition = window.enable_window_composition()?;
            let spare = SPARE.with(|pool| {
                let mut pool = pool.borrow_mut();
                let index = pool.iter().position(|(id, _)| *id == window_id)?;
                Some(pool.swap_remove(index).1)
            });
            let surface = match spare {
                Some(surface) => surface,
                None => composition.create_native_surface()?,
            };

            let handle = surface.platform_surface()?.platform_handle()?;
            let visual: IDCompositionVisual = handle
                .downcast::<IUnknown>()
                .map_err(|_| anyhow!("the native surface is not a DirectComposition visual"))?
                .cast()
                .context("casting to IDCompositionVisual")?;
            // SAFETY: wgpu takes its own reference to the visual and holds it
            // for as long as the swap chain lives.
            let swap_chain = unsafe {
                gpu.instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CompositionVisual(
                    visual.as_raw(),
                ))
            }
            .context("creating a wgpu surface on the composition visual")?;
            let config = surface_config(&gpu, &swap_chain)?;
            swap_chain.configure(&gpu.device, &config);

            // Pointer input over the surface comes here rather than to GPUI
            // listeners, in window logical pixels.
            let input_owner = owner.clone();
            let shared = Rc::new(Shared {
                gpu,
                window: window_id,
                surface: surface.clone(),
                swap_chain,
                config: RefCell::new(config),
                needs_commit: Cell::new(true),
                shown: Cell::new(false),
                live: Cell::new(0),
                redraw_queued: Cell::new(false),
                last_present: Cell::new(Instant::now()),
                owner,
                executor: cx.foreground_executor().clone(),
                timers: cx.background_executor().clone(),
                origin: Cell::new(Point::default()),
                scale_factor: Cell::new(1.0),
            });
            let weak = Rc::downgrade(&shared);
            composition.on_input(surface.id(), move |event| {
                // A divider drag in progress: let GPUI's listeners have it.
                if super::input_suspended() {
                    return DispatchEventResult {
                        propagate: true,
                        default_prevented: false,
                    };
                }
                let Some(shared) = weak.upgrade() else {
                    return DispatchEventResult {
                        propagate: true,
                        default_prevented: false,
                    };
                };
                let origin = shared.origin.get();
                let scale = shared.scale_factor.get();
                let input = match event {
                    PlatformInput::MouseDown(event) => pointer_input(
                        Some(event.button),
                        event.position,
                        origin,
                        event.modifiers,
                        scale,
                    ),
                    PlatformInput::MouseUp(event) => pointer_input(
                        None,
                        event.position,
                        origin,
                        event.modifiers,
                        scale,
                    ),
                    PlatformInput::MouseMove(event) => pointer_input(
                        event.pressed_button,
                        event.position,
                        origin,
                        event.modifiers,
                        scale,
                    ),
                    PlatformInput::Scroll(event) => {
                        let (scroll_x, scroll, precise) = scroll_pixels_xy(event.delta);
                        let mut input = pointer_input(
                            None,
                            event.position,
                            origin,
                            event.modifiers,
                            scale,
                        );
                        input.scroll = Some(scroll);
                        input.scroll_x = scroll_x;
                        input.scroll_precise = precise;
                        input
                    }
                    _ => {
                        return DispatchEventResult {
                            propagate: true,
                            default_prevented: false,
                        };
                    }
                };
                let changed = input_owner
                    .upgrade()
                    .is_some_and(|owner| owner.borrow_mut().feed(input));
                if changed {
                    shared.queue_redraw();
                }
                DispatchEventResult {
                    propagate: false,
                    default_prevented: false,
                }
            })?;

            Ok(Self { shared })
        }

        pub(super) fn gpu(&self) -> &Rc<Gpu> {
            &self.shared.gpu
        }

        /// Puts the surface where GPUI laid the element out, resizing the swap
        /// chain to match. True when it was resized.
        pub(super) fn place(&self, bounds: Bounds<Pixels>, scale: f32) -> Result<bool> {
            let shared = &self.shared;
            shared.origin.set(bounds.origin);
            shared.scale_factor.set(scale);
            let device: Bounds<DevicePixels> = bounds.to_device_pixels(scale);
            if device.size.width.0 <= 0 || device.size.height.0 <= 0 {
                shared.hide();
                return Ok(false);
            }
            shared.surface.platform_surface()?.set_bounds(device)?;
            shared.shown.set(true);

            let max = shared.gpu.max_texture;
            let size = (
                (device.size.width.0 as u32).min(max),
                (device.size.height.0 as u32).min(max),
            );
            let mut config = shared.config.borrow_mut();
            if (config.width, config.height) == size {
                return Ok(false);
            }
            (config.width, config.height) = size;
            shared.swap_chain.configure(&shared.gpu.device, &config);
            shared.needs_commit.set(true);
            Ok(true)
        }

        pub(super) fn paint(
            &self,
            id: &GlobalElementId,
            dirty: bool,
            window: &mut Window,
            draw: &mut dyn FnMut(&wgpu::TextureView, (u32, u32)),
        ) {
            let shared = &self.shared;
            window.with_element_state(id, |token: Option<LiveToken>, _| {
                let token = token
                    .filter(|token| Rc::ptr_eq(&token.0, shared))
                    .unwrap_or_else(|| LiveToken::new(shared));
                ((), token)
            });
            if dirty {
                shared.render(draw);
            }
        }

        pub(super) fn render(&self, draw: &mut dyn FnMut(&wgpu::TextureView, (u32, u32))) {
            self.shared.render(draw);
        }
    }

    fn surface_config(
        gpu: &Gpu,
        swap_chain: &wgpu::Surface<'_>,
    ) -> Result<wgpu::SurfaceConfiguration> {
        let capabilities = swap_chain.get_capabilities(&gpu.adapter);
        anyhow::ensure!(
            capabilities.formats.contains(&gpu.target_format),
            "the composition swap chain cannot use {:?}",
            gpu.target_format
        );
        // Frames are presented on the UI thread, so don't wait for vblank:
        // Mailbox replaces a queued frame instead of blocking. DWM composes
        // the visual, so nothing tears either way.
        let present_mode = [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Fifo]
            .into_iter()
            .find(|mode| capabilities.present_modes.contains(mode))
            .unwrap_or(wgpu::PresentMode::Fifo);
        Ok(wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: gpu.target_format,
            width: 1,
            height: 1,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            color_space: wgpu::SurfaceColorSpace::Auto,
            view_formats: Vec::new(),
        })
    }
}

#[cfg(test)]
mod pointer_tests {
    use super::{advance_virtual_pointer, pointer_at_edge};
    use gpui::{point, px};

    #[test]
    fn window_edge_uses_a_two_pixel_margin() {
        assert!(pointer_at_edge(0.0, 300.0, 800.0, 600.0));
        assert!(pointer_at_edge(1.9, 300.0, 800.0, 600.0));
        assert!(!pointer_at_edge(2.1, 300.0, 800.0, 600.0));
        assert!(pointer_at_edge(799.0, 300.0, 800.0, 600.0));
        assert!(pointer_at_edge(400.0, 0.0, 800.0, 600.0));
        assert!(pointer_at_edge(400.0, 599.0, 800.0, 600.0));
        assert!(!pointer_at_edge(400.0, 300.0, 800.0, 600.0));
    }

    #[test]
    fn virtual_pointer_accumulates_unbounded_relative_motion() {
        let mut position = point(px(780.0), px(300.0));
        for _ in 0..1000 {
            position = advance_virtual_pointer(position, (4.0, -1.0));
        }
        assert_eq!(position, point(px(4780.0), px(-700.0)));
        assert_eq!(
            advance_virtual_pointer(point(px(10.0), px(20.0)), (-2.5, 3.0)),
            point(px(7.5), px(23.0))
        );
    }
}
