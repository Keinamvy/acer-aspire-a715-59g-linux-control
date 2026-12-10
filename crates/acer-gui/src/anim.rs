use std::cell::{Cell, RefCell};
use std::rc::Rc;

use libadwaita as adw;
use libadwaita::prelude::*;

/// Smooth scalar interpolator backed by `adw::TimedAnimation` (150-220ms).
#[derive(Clone)]
pub struct AnimatedScalar {
    current: Rc<Cell<f64>>,
    target: Rc<Cell<f64>>,
    duration_ms: u32,
    anim: Rc<RefCell<Option<adw::TimedAnimation>>>,
    widget: gtk4::Widget,
    on_step: Rc<dyn Fn(f64)>,
}

impl AnimatedScalar {
    pub fn new(
        widget: &impl IsA<gtk4::Widget>,
        initial: f64,
        duration_ms: u32,
        on_step: impl Fn(f64) + 'static,
    ) -> Self {
        let scalar = Self {
            current: Rc::new(Cell::new(initial)),
            target: Rc::new(Cell::new(initial)),
            duration_ms: duration_ms.clamp(120, 320),
            anim: Rc::new(RefCell::new(None)),
            widget: widget.clone().upcast(),
            on_step: Rc::new(on_step),
        };
        (scalar.on_step)(initial);
        scalar
    }

    pub fn animate_to(&self, next_target: f64) {
        if (next_target - self.target.get()).abs() < 1e-4 {
            return;
        }
        let from = self.current.get();
        if (next_target - from).abs() < 1e-4 {
            self.target.set(next_target);
            (self.on_step)(next_target);
            return;
        }

        if let Some(prev) = self.anim.borrow_mut().take() {
            prev.pause();
        }

        self.target.set(next_target);
        let current = self.current.clone();
        let on_step = self.on_step.clone();

        let cb_target = adw::CallbackAnimationTarget::new(move |val| {
            current.set(val);
            on_step(val);
        });
        let anim = adw::TimedAnimation::new(&self.widget, from, next_target, self.duration_ms, cb_target);
        anim.set_easing(adw::Easing::EaseOutCubic);
        anim.play();
        *self.anim.borrow_mut() = Some(anim);
    }
}

/// Interactive spring interpolator backed by `adw::SpringAnimation`.
#[derive(Clone)]
pub struct SpringScalar {
    current: Rc<Cell<f64>>,
    target: Rc<Cell<f64>>,
    anim: Rc<RefCell<Option<adw::SpringAnimation>>>,
    widget: gtk4::Widget,
    on_step: Rc<dyn Fn(f64)>,
}

impl SpringScalar {
    pub fn new(
        widget: &impl IsA<gtk4::Widget>,
        initial: f64,
        on_step: impl Fn(f64) + 'static,
    ) -> Self {
        Self {
            current: Rc::new(Cell::new(initial)),
            target: Rc::new(Cell::new(initial)),
            anim: Rc::new(RefCell::new(None)),
            widget: widget.clone().upcast(),
            on_step: Rc::new(on_step),
        }
    }

    pub fn animate_to(&self, next_target: f64) {
        if (next_target - self.target.get()).abs() < 1e-3 {
            return;
        }
        let from = self.current.get();
        if let Some(prev) = self.anim.borrow_mut().take() {
            prev.pause();
        }

        self.target.set(next_target);
        let current = self.current.clone();
        let on_step = self.on_step.clone();

        let params = adw::SpringParams::new(0.86, 1.0, 260.0);
        let cb_target = adw::CallbackAnimationTarget::new(move |val| {
            current.set(val);
            on_step(val);
        });
        let anim = adw::SpringAnimation::new(&self.widget, from, next_target, params, cb_target);
        anim.play();
        *self.anim.borrow_mut() = Some(anim);
    }
}
