//! Edge-triggered relative pointer capture for viewport drags.
//!
//! Inside the window a drag reads absolute pointer positions and leaves the
//! cursor visible. Once a drag reaches a window edge, the viewport locks the
//! pointer: the cursor is hidden and the platform mouse/cursor association is
//! detached, so mouse-drag events carry relative deltas even though the
//! cursor stays still. That lets an orbit continue past the screen edge, the
//! same contract the web client gets from the Pointer Lock API. Releasing the
//! button (or dropping the viewport) restores the cursor and association.
//!
//! Only macOS has a platform backend today; elsewhere [`PointerCapture::begin`]
//! returns `false` and the viewport keeps its ordinary absolute drag behavior.

pub(crate) struct PointerCapture {
    active: bool,
    #[cfg(target_os = "macos")]
    monitor: Option<objc2::rc::Retained<objc2::runtime::AnyObject>>,
    /// Kept alive until the monitor is removed; AppKit's monitor retains its
    /// handler block, but holding it here avoids relying on that detail.
    #[cfg(target_os = "macos")]
    block: Option<Box<dyn std::any::Any>>,
    #[cfg(target_os = "macos")]
    cursor_hidden: bool,
}

impl PointerCapture {
    pub(crate) const fn new() -> Self {
        Self {
            active: false,
            #[cfg(target_os = "macos")]
            monitor: None,
            #[cfg(target_os = "macos")]
            block: None,
            #[cfg(target_os = "macos")]
            cursor_hidden: false,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    /// Engage relative pointer capture. Returns whether capture is active.
    pub(crate) fn begin(&mut self) -> bool {
        if self.active {
            return true;
        }
        #[cfg(target_os = "macos")]
        {
            if self.begin_macos() {
                self.active = true;
                return true;
            }
        }
        let _ = self;
        false
    }

    /// Drain the relative pointer movement accumulated since the last call,
    /// in logical pixels with y down. `None` when capture is inactive.
    pub(crate) fn take_delta(&mut self) -> Option<(f32, f32)> {
        if !self.active {
            return None;
        }
        #[cfg(target_os = "macos")]
        {
            Some(PENDING_DELTA.with(|pending| pending.replace((0.0, 0.0))))
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Restore the cursor and the platform mouse/cursor association.
    pub(crate) fn end(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(target_os = "macos")]
        self.end_macos();
        self.active = false;
    }
}

impl Drop for PointerCapture {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    static PENDING_DELTA: std::cell::Cell<(f32, f32)> =
        const { std::cell::Cell::new((0.0, 0.0)) };
}

#[cfg(target_os = "macos")]
impl PointerCapture {
    fn begin_macos(&mut self) -> bool {
        use block2::RcBlock;
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSCursor, NSEvent, NSEventMask};
        use objc2_core_graphics::{CGAssociateMouseAndMouseCursorPosition, CGError};
        use std::ptr::NonNull;

        if MainThreadMarker::new().is_none() {
            return false;
        }
        let mask = NSEventMask::LeftMouseDragged
            | NSEventMask::RightMouseDragged
            | NSEventMask::OtherMouseDragged
            | NSEventMask::MouseMoved;
        let block = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: AppKit hands the monitor a valid event for the call.
            let event = unsafe { event.as_ref() };
            let dx = event.deltaX() as f32;
            let dy = event.deltaY() as f32;
            PENDING_DELTA.with(|pending| {
                let (x, y) = pending.get();
                pending.set((x + dx, y + dy));
            });
            event as *const NSEvent as *mut NSEvent
        });
        let block_ref: &block2::DynBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent> = &block;
        // SAFETY: returning the incoming event unchanged keeps dispatch intact.
        let Some(monitor) =
            (unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, block_ref) })
        else {
            return false;
        };
        if CGAssociateMouseAndMouseCursorPosition(false) != CGError::Success {
            // SAFETY: `monitor` came from addLocalMonitor... above.
            unsafe { NSEvent::removeMonitor(&monitor) };
            return false;
        }
        // The monitor already recorded this event's delta before the listener
        // saw it; clear it so the edge event is not applied twice.
        PENDING_DELTA.with(|pending| pending.set((0.0, 0.0)));
        NSCursor::hide();
        self.monitor = Some(monitor);
        self.block = Some(Box::new(block));
        self.cursor_hidden = true;
        true
    }

    fn end_macos(&mut self) {
        use objc2_app_kit::{NSCursor, NSEvent};
        use objc2_core_graphics::CGAssociateMouseAndMouseCursorPosition;

        if let Some(monitor) = self.monitor.take() {
            // SAFETY: `monitor` came from addLocalMonitor... in begin_macos.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
        self.block = None;
        PENDING_DELTA.with(|pending| pending.set((0.0, 0.0)));
        CGAssociateMouseAndMouseCursorPosition(true);
        if self.cursor_hidden {
            NSCursor::unhide();
            self.cursor_hidden = false;
        }
    }
}
