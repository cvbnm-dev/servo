/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::time::Instant;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::IdleDeadlineBinding::IdleDeadlineMethods;
use crate::dom::bindings::codegen::Bindings::PerformanceBinding::DOMHighResTimeStamp;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::event_loop::script_thread::with_script_thread;

#[dom_struct]
pub(crate) struct IdleDeadline {
    reflector_: Reflector,
    /// A timeout runs outside an idle period and has no time budget.
    deadline: Cell<Option<Instant>>,
}

impl IdleDeadline {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        deadline: Option<Instant>,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                deadline: Cell::new(deadline),
            }),
            global,
        )
    }
}

impl IdleDeadlineMethods<crate::DomTypeHolder> for IdleDeadline {
    /// <https://w3c.github.io/requestidlecallback/#dom-idledeadline-timeremaining>
    fn TimeRemaining(&self) -> DOMHighResTimeStamp {
        let Some(limit) = self.deadline.get() else {
            return Finite::wrap(0.);
        };
        let deadline =
            with_script_thread(|thread| Some(thread.idle_deadline(limit))).unwrap_or(limit);
        self.deadline.set(Some(deadline));
        let remaining = deadline.saturating_duration_since(Instant::now());
        // Match the 10 microsecond precision of Performance.now().
        Finite::wrap((remaining.as_micros() / 10) as f64 / 100.)
    }

    /// <https://w3c.github.io/requestidlecallback/#dom-idledeadline-didtimeout>
    fn DidTimeout(&self) -> bool {
        self.deadline.get().is_none()
    }
}
