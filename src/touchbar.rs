//! Touch Bar output (`--touchbar`).
//!
//! Only the frontmost app normally owns the Touch Bar, and while macava runs
//! that is the terminal. Like MTMR and Pock, we use AppKit's private
//! "system modal" Touch Bar API so a background app can show its bar anyway.
//!
//! Drawing is plain Core Animation: one gradient layer filling the bar,
//! masked by one layer per bar whose height is updated every frame.

use crate::{audio::Capture, dsp::Analyzer, render::Rgb};
use anyhow::{bail, Result};
use core_foundation::array::CFArray;
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::string::CFString;
use objc2::encode::{Encode, Encoding, RefEncode};
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{msg_send, sel};
use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Width of the visualizer in points. A full-width system-modal bar gets the
/// whole 1004-point Touch Bar (the same on every Touch Bar Mac).
const BAR_AREA_WIDTH: f64 = 1000.0;
/// The Touch Bar is 30 points tall.
const BAR_AREA_HEIGHT: f64 = 30.0;
const ITEM_ID: &str = "io.github.loganvsyou.macava.bars";
/// A left-to-right swipe at least this long (in points) stops macava.
const SWIPE_DISTANCE: f64 = 400.0;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}
unsafe impl Encode for CGPoint {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for CGSize {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for CGRect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect { origin: CGPoint { x, y }, size: CGSize { width: w, height: h } }
}

/// Opaque CoreGraphics colour, passed to `-[CALayer setBackgroundColor:]`.
#[repr(C)]
struct CGColor {
    _private: [u8; 0],
}
unsafe impl RefEncode for CGColor {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColor", &[]));
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}
#[link(name = "QuartzCore", kind = "framework")]
extern "C" {}
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorCreateSRGB(r: f64, g: f64, b: f64, a: f64) -> *const CGColor;
}
extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
}

fn class(name: &CStr) -> Result<&'static AnyClass> {
    match AnyClass::get(name) {
        Some(c) => Ok(c),
        None => bail!("{} is unavailable on this macOS", name.to_string_lossy()),
    }
}

fn responds(cls: &AnyClass, sel: Sel) -> bool {
    let ok: Bool = unsafe { msg_send![cls, respondsToSelector: sel] };
    ok.as_bool()
}

/// A CGColor owned as a CFType, so arrays of them can be built and freed.
fn cg_color((r, g, b): Rgb) -> CFType {
    let f = |c: u8| c as f64 / 255.0;
    unsafe { CFType::wrap_under_create_rule(CGColorCreateSRGB(f(r), f(g), f(b), 1.0) as CFTypeRef) }
}

// ---- Swipe-to-stop -------------------------------------------------------
//
// AppKit delivers Touch Bar touches to the view under the finger through
// -touchesBegan/Moved/Ended/CancelledWithEvent:, so the bar view is a small
// NSView subclass registered at runtime. The callbacks run on the main
// thread inside our event pump; they record where a touch started and set
// SWIPE_STOP once it has travelled far enough to the right.

const NO_TOUCH: u64 = u64::MAX;
static SWIPE_START_X: AtomicU64 = AtomicU64::new(NO_TOUCH);
static SWIPE_STOP: AtomicBool = AtomicBool::new(false);

const PHASE_BEGAN: usize = 1 << 0;
const PHASE_MOVED: usize = 1 << 1;
const PHASE_ENDED: usize = 1 << 3;
const TOUCH_TYPE_MASK_DIRECT: usize = 1 << 0;

/// True when a touch that started at `start_x` and is now at `x` counts as a
/// left-to-right swipe.
fn is_stop_swipe(start_x: f64, x: f64) -> bool {
    x - start_x >= SWIPE_DISTANCE
}

/// x position (in the view) of a touch in `phase`, if any.
unsafe fn touch_x(view: *mut AnyObject, event: *mut AnyObject, phase: usize) -> Option<f64> {
    if event.is_null() {
        return None;
    }
    let touches: *mut AnyObject = msg_send![event, touchesMatchingPhase: phase, inView: view];
    if touches.is_null() {
        return None;
    }
    let touch: *mut AnyObject = msg_send![touches, anyObject];
    if touch.is_null() {
        return None;
    }
    let p: CGPoint = msg_send![touch, locationInView: view];
    Some(p.x)
}

fn check_swipe(x: f64) {
    let start = SWIPE_START_X.load(Ordering::Relaxed);
    if start != NO_TOUCH && is_stop_swipe(f64::from_bits(start), x) {
        SWIPE_STOP.store(true, Ordering::Relaxed);
    }
}

unsafe extern "C-unwind" fn touches_began(this: *mut AnyObject, _: Sel, event: *mut AnyObject) {
    if let Some(x) = touch_x(this, event, PHASE_BEGAN) {
        SWIPE_START_X.store(x.to_bits(), Ordering::Relaxed);
    }
}

unsafe extern "C-unwind" fn touches_moved(this: *mut AnyObject, _: Sel, event: *mut AnyObject) {
    if let Some(x) = touch_x(this, event, PHASE_MOVED) {
        check_swipe(x);
    }
}

unsafe extern "C-unwind" fn touches_ended(this: *mut AnyObject, _: Sel, event: *mut AnyObject) {
    if let Some(x) = touch_x(this, event, PHASE_ENDED) {
        check_swipe(x);
    }
    SWIPE_START_X.store(NO_TOUCH, Ordering::Relaxed);
}

unsafe extern "C-unwind" fn touches_cancelled(_: *mut AnyObject, _: Sel, _: *mut AnyObject) {
    SWIPE_START_X.store(NO_TOUCH, Ordering::Relaxed);
}

/// NSView subclass that reports Touch Bar swipes.
fn swipe_view_class() -> Result<&'static AnyClass> {
    if let Some(cls) = AnyClass::get(c"MacavaSwipeView") {
        return Ok(cls);
    }
    let Some(mut builder) = ClassBuilder::new(c"MacavaSwipeView", class(c"NSView")?) else {
        bail!("could not create the Touch Bar view class");
    };
    type TouchFn = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject);
    unsafe {
        builder.add_method(sel!(touchesBeganWithEvent:), touches_began as TouchFn);
        builder.add_method(sel!(touchesMovedWithEvent:), touches_moved as TouchFn);
        builder.add_method(sel!(touchesEndedWithEvent:), touches_ended as TouchFn);
        builder.add_method(sel!(touchesCancelledWithEvent:), touches_cancelled as TouchFn);
    }
    Ok(builder.register())
}

pub struct Layout {
    pub bar_width: f64,
    pub gap: f64,
}

pub fn run(capture: &mut Capture, analyzer: &mut Analyzer, colors: &[Rgb], layout: Layout, fps: u32) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        ctrlc::set_handler(move || stop.store(true, Ordering::SeqCst))?;
    }

    // The system-modal API lives in DFRFoundation; make sure it is loaded.
    let dfr = c"/System/Library/PrivateFrameworks/DFRFoundation.framework/DFRFoundation";
    if unsafe { dlopen(dfr.as_ptr(), 1) }.is_null() {
        bail!("this Mac has no Touch Bar support (DFRFoundation not found)");
    }

    unsafe {
        let ns_app = class(c"NSApplication")?;
        let touch_bar_cls = class(c"NSTouchBar")?;
        let present = sel!(presentSystemModalTouchBar:systemTrayItemIdentifier:);
        let present_legacy = sel!(presentSystemModalFunctionBar:systemTrayItemIdentifier:);
        if !responds(touch_bar_cls, present) && !responds(touch_bar_cls, present_legacy) {
            bail!("this macOS has no system-modal Touch Bar API");
        }

        // A background ("accessory") app: no Dock icon, no menu bar.
        let app: *mut AnyObject = msg_send![ns_app, sharedApplication];
        let _: Bool = msg_send![app, setActivationPolicy: 1isize];
        let _: () = msg_send![app, finishLaunching];

        // The view that will sit on the Touch Bar.
        let bounds = rect(0.0, 0.0, BAR_AREA_WIDTH, BAR_AREA_HEIGHT);
        let alloc: Allocated<AnyObject> = msg_send![swipe_view_class()?, alloc];
        let view: Retained<AnyObject> = msg_send![alloc, initWithFrame: bounds];
        let _: () = msg_send![&*view, setWantsLayer: true];
        let _: () = msg_send![&*view, setAllowedTouchTypes: TOUCH_TYPE_MASK_DIRECT];
        let anchor: *mut AnyObject = msg_send![&*view, widthAnchor];
        let constraint: *mut AnyObject = msg_send![anchor, constraintEqualToConstant: BAR_AREA_WIDTH];
        let _: () = msg_send![constraint, setActive: true];
        let root: *mut AnyObject = msg_send![&*view, layer];

        // Gradient (bottom -> top) showing through a mask made of the bars.
        let gradient: Retained<AnyObject> = msg_send![class(c"CAGradientLayer")?, layer];
        let _: () = msg_send![&*gradient, setFrame: bounds];
        let stops: Vec<CFType> = if colors.len() == 1 {
            vec![cg_color(colors[0]), cg_color(colors[0])]
        } else {
            colors.iter().map(|&c| cg_color(c)).collect()
        };
        let stops = CFArray::from_CFTypes(&stops);
        let _: () = msg_send![&*gradient, setColors: stops.as_concrete_TypeRef() as *const AnyObject];
        let mask: Retained<AnyObject> = msg_send![class(c"CALayer")?, layer];
        let _: () = msg_send![&*mask, setFrame: bounds];
        let _: () = msg_send![&*gradient, setMask: &*mask];
        let _: () = msg_send![root, addSublayer: &*gradient];

        let slot = layout.bar_width + layout.gap;
        let count = (((BAR_AREA_WIDTH + layout.gap) / slot) as usize).max(1);
        let x0 = (BAR_AREA_WIDTH - (count as f64 * slot - layout.gap)) / 2.0;
        let white = cg_color((255, 255, 255));
        let mut bars = Vec::with_capacity(count);
        for i in 0..count {
            let bar: Retained<AnyObject> = msg_send![class(c"CALayer")?, layer];
            let _: () = msg_send![&*bar, setBackgroundColor: white.as_CFTypeRef() as *const CGColor];
            let _: () = msg_send![&*bar, setCornerRadius: (layout.bar_width / 2.0).min(1.5)];
            let _: () = msg_send![&*bar, setFrame: rect(x0 + i as f64 * slot, 0.0, layout.bar_width, 0.0)];
            let _: () = msg_send![&*mask, addSublayer: &*bar];
            bars.push((bar, x0 + i as f64 * slot));
        }
        analyzer.set_bars(count);

        // Wrap the view in a Touch Bar item and present it system-wide.
        let ident = CFString::new(ITEM_ID);
        let ident_obj = ident.as_concrete_TypeRef() as *const AnyObject;
        let alloc: Allocated<AnyObject> = msg_send![class(c"NSCustomTouchBarItem")?, alloc];
        let item: Retained<AnyObject> = msg_send![alloc, initWithIdentifier: ident_obj];
        let _: () = msg_send![&*item, setView: &*view];
        let alloc: Allocated<AnyObject> = msg_send![touch_bar_cls, alloc];
        let touch_bar: Retained<AnyObject> = msg_send![alloc, init];
        let items: *mut AnyObject = msg_send![class(c"NSSet")?, setWithObject: &*item];
        let _: () = msg_send![&*touch_bar, setTemplateItems: items];
        let ids = CFArray::from_CFTypes(&[ident.clone()]);
        let _: () = msg_send![&*touch_bar, setDefaultItemIdentifiers: ids.as_concrete_TypeRef() as *const AnyObject];

        // Placement 1 covers the whole Touch Bar, as MTMR and Pock do, so a
        // Touch Bar customizer that is already running can't sit on top of us.
        let present_placed = sel!(presentSystemModalTouchBar:placement:systemTrayItemIdentifier:);
        if responds(touch_bar_cls, present_placed) {
            let _: () = msg_send![touch_bar_cls, presentSystemModalTouchBar: &*touch_bar, placement: 1isize, systemTrayItemIdentifier: ident_obj];
        } else if responds(touch_bar_cls, present) {
            let _: () = msg_send![touch_bar_cls, presentSystemModalTouchBar: &*touch_bar, systemTrayItemIdentifier: ident_obj];
        } else {
            let _: () = msg_send![touch_bar_cls, presentSystemModalFunctionBar: &*touch_bar, systemTrayItemIdentifier: ident_obj];
        }
        println!("Showing on the Touch Bar. Swipe left to right across it, or press Ctrl-C, to stop.");

        // Our own run loop: pump AppKit events, then redraw at `fps`.
        let ca_transaction = class(c"CATransaction")?;
        let distant_past: *mut AnyObject = msg_send![class(c"NSDate")?, distantPast];
        let mode = CFString::new("kCFRunLoopDefaultMode");
        let mode_obj = mode.as_concrete_TypeRef() as *const AnyObject;
        let frame = Duration::from_secs_f64(1.0 / fps as f64);
        let mut samples = vec![0.0f32; 4096];

        while !stop.load(Ordering::SeqCst) && !SWIPE_STOP.load(Ordering::Relaxed) {
            let start = Instant::now();
            autoreleasepool(|_| {
                loop {
                    let event: *mut AnyObject = msg_send![app,
                        nextEventMatchingMask: u64::MAX,
                        untilDate: distant_past,
                        inMode: mode_obj,
                        dequeue: true];
                    if event.is_null() {
                        break;
                    }
                    let _: () = msg_send![app, sendEvent: event];
                }

                if capture.maintain() {
                    analyzer.set_sample_rate(capture.sample_rate as f32);
                }
                capture.ring.lock().expect("audio thread panicked").snapshot(&mut samples);
                let heights = analyzer.process(&samples);

                let _: () = msg_send![ca_transaction, begin];
                let _: () = msg_send![ca_transaction, setDisableActions: true];
                for ((bar, x), &v) in bars.iter().zip(heights) {
                    // Half-point steps = one Touch Bar pixel; silence draws nothing.
                    let h = (v as f64 * BAR_AREA_HEIGHT * 2.0).floor() / 2.0;
                    let _: () = msg_send![&**bar, setFrame: rect(*x, 0.0, layout.bar_width, h)];
                }
                let _: () = msg_send![ca_transaction, commit];
            });
            if let Some(rest) = frame.checked_sub(start.elapsed()) {
                std::thread::sleep(rest);
            }
        }

        let dismiss = sel!(dismissSystemModalTouchBar:);
        let dismiss_legacy = sel!(dismissSystemModalFunctionBar:);
        if responds(touch_bar_cls, dismiss) {
            let _: () = msg_send![touch_bar_cls, dismissSystemModalTouchBar: &*touch_bar];
        } else if responds(touch_bar_cls, dismiss_legacy) {
            let _: () = msg_send![touch_bar_cls, dismissSystemModalFunctionBar: &*touch_bar];
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_long_rightward_swipes_stop() {
        assert!(is_stop_swipe(50.0, 50.0 + SWIPE_DISTANCE));
        assert!(is_stop_swipe(0.0, 1000.0));
        assert!(!is_stop_swipe(100.0, 100.0)); // tap
        assert!(!is_stop_swipe(100.0, 300.0)); // short drag
        assert!(!is_stop_swipe(900.0, 100.0)); // right-to-left
    }
}
