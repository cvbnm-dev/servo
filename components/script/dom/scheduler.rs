/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use script_bindings::callback::{RootedCallback, TracedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::abortsignal::{AbortAlgorithm, AbortSignal};
use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::AbortSignalBinding::AbortSignalMethods;
use crate::dom::bindings::codegen::Bindings::SchedulerBinding::{
    SchedulerMethods, SchedulerPostTaskCallback, SchedulerPostTaskOptions, TaskPriority,
};
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;
use crate::tasks::task_source::TaskSourceName;

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct PendingTask {
    callback: TracedCallback<SchedulerPostTaskCallback>,
    promise: TracedPromise,
    signal: Option<Dom<AbortSignal>>,
    priority: usize,
}

/// <https://wicg.github.io/scheduling-apis/#sec-scheduler>
#[dom_struct]
pub(crate) struct Scheduler {
    reflector_: Reflector,
    next_id: Cell<u64>,
    /// Delayed tasks enter a priority queue only when their delay has elapsed.
    pending: DomRefCell<HashMap<u64, PendingTask>>,
    ready: DomRefCell<Vec<VecDeque<(u64, u64)>>>,
    turn_queued: Cell<bool>,
}

impl Scheduler {
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                next_id: Cell::new(0),
                pending: Default::default(),
                ready: DomRefCell::new(vec![VecDeque::new(); 3]),
                turn_queued: Cell::new(false),
            }),
            global,
        )
    }

    /// Queue at most one turn per global. Pick the priority when the turn
    /// starts, so synchronous posts and intervening microtasks can change it.
    fn enqueue(&self, id: u64) {
        let Some(priority) = self.pending.borrow().get(&id).map(|task| task.priority) else {
            return;
        };
        // The enqueue order is shared by all globals on this event loop.
        thread_local! { static ORDER: Cell<u64> = const { Cell::new(0) }; }
        let order = ORDER.with(|counter| counter.replace(counter.get() + 1));
        self.ready.borrow_mut()[priority].push_back((order, id));
        self.queue_turn();
    }

    pub(crate) fn first_runnable(&self) -> Option<(usize, u64)> {
        self.ready
            .borrow()
            .iter()
            .enumerate()
            .find_map(|(priority, queue)| queue.front().map(|(order, _)| (priority, *order)))
    }

    fn queue_turn(&self) {
        if self.turn_queued.replace(true) {
            return;
        }
        let scheduler = Trusted::new(self);
        self.global().task_manager().scheduler_task_source().queue(
            task!(run_scheduler_task: move |cx| {
                scheduler.root().run_next(cx);
            }),
        );
    }

    fn run_next(&self, cx: &mut JSContext) {
        self.turn_queued.set(false);
        let Some(key) = self.first_runnable() else {
            // Every remaining task was aborted before this turn.
            return;
        };
        // Yield this turn if another active window should run first. Keep
        // the actual callback tied to its own document's cancellable source.
        if let Some(window) = self.global().downcast::<Window>()
            && window.script_thread().has_earlier_scheduler_task(key)
        {
            self.queue_turn();
            return;
        }
        let (_, id) = self.ready.borrow_mut()[key.0].pop_front().unwrap();
        if self.first_runnable().is_some() {
            self.queue_turn();
        }
        let task = self.pending.borrow_mut().remove(&id).unwrap();
        let callback = task.callback.root(cx);
        let promise = task.promise.root(cx);
        if let Some(signal) = task.signal {
            signal.remove_scheduler_task(self, id);
        }

        // The task is no longer abortable, including while assimilating a
        // returned promise. Do not hold either queue across script execution.
        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut value = UndefinedValue());
        match callback.Call__(cx, value.handle_mut(), ExceptionHandling::Rethrow) {
            Ok(()) => promise.resolve(cx, value.handle()),
            Err(error) => promise.reject_error(cx, error),
        }
    }

    pub(crate) fn abort(&self, cx: &mut JSContext, id: u64, reason: HandleValue) {
        let Some(task) = self.pending.borrow_mut().remove(&id) else {
            return;
        };
        self.ready.borrow_mut()[task.priority].retain(|(_, entry)| *entry != id);
        let promise = task.promise.root(cx);
        promise.reject_native(cx, &reason);
    }

    pub(crate) fn clear(&self) {
        for (id, task) in self.pending.borrow_mut().drain() {
            if let Some(signal) = task.signal {
                signal.remove_scheduler_task(self, id);
            }
        }
        for queue in self.ready.borrow_mut().iter_mut() {
            queue.clear();
        }
        self.turn_queued.set(false);
    }
}

impl SchedulerMethods<DomTypeHolder> for Scheduler {
    /// <https://wicg.github.io/scheduling-apis/#dom-scheduler-posttask>
    fn PostTask(
        &self,
        cx: &mut CurrentRealm,
        callback: RootedCallback<SchedulerPostTaskCallback>,
        options: &SchedulerPostTaskOptions,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if let Some(signal) = options.signal.as_ref().filter(|signal| signal.aborted()) {
            rooted!(&in(cx) let mut reason = UndefinedValue());
            signal.Reason(reason.handle_mut());
            promise.reject_native(cx, &reason.handle());
            return promise;
        }

        let global = self.global();
        if global
            .task_manager()
            .canceller(TaskSourceName::Scheduler)
            .cancelled()
        {
            return promise;
        }
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        let priority = match options.priority.unwrap_or(TaskPriority::User_visible) {
            TaskPriority::User_blocking => 0,
            TaskPriority::User_visible => 1,
            TaskPriority::Background => 2,
        };
        self.pending.borrow_mut().insert(
            id,
            PendingTask {
                callback: callback.to_traced(),
                promise: promise.to_traced(),
                signal: options.signal.clone(),
                priority,
            },
        );
        if let Some(signal) = &options.signal {
            signal.add(&AbortAlgorithm::SchedulerTask(Dom::from_ref(self), id));
        }
        if options.delay == 0 {
            self.enqueue(id);
        } else {
            // Capture only the identifier. Aborting the task releases all
            // references even when the associated timeout is far in the future.
            global.run_steps_after_a_timeout(
                DOMString::from_static("scheduler-postTask"),
                options.delay as i64,
                move |cx, global| global.scheduler(cx).enqueue(id),
            );
        }
        promise
    }
}
