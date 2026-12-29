/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use script_bindings::callback::{OwnerWindow, RootedCallback, TracedCallback};
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::callback::ExceptionHandling::Rethrow;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::NodeFilterBinding::{NodeFilter, NodeFilterConstants};
use crate::dom::bindings::codegen::Bindings::NodeIteratorBinding::NodeIteratorMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::root::{Dom, DomRoot, MutDom, MutNullableDom};
use crate::dom::document::Document;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;

#[dom_struct]
pub(crate) struct NodeIterator {
    reflector_: Reflector,
    root_node: Dom<Node>,
    #[conditional_malloc_size_of]
    cursor: Rc<NodeIteratorCursor>,
    what_to_show: u32,
    filter: Filter,
    active: Cell<bool>,
}

/// The iterator traces its cursor. The root only needs a weak reference so
/// removals can adjust the position without keeping the iterator or filter alive.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::allow_unrooted_in_rc)]
pub(crate) struct NodeIteratorCursor {
    #[ignore_malloc_size_of = "Defined in rust-mozjs"]
    reference_node: MutDom<Node>,
    pointer_before_reference_node: Cell<bool>,
    candidate: MutNullableDom<Node>,
    pointer_before_candidate: Cell<bool>,
}

impl NodeIteratorCursor {
    /// <https://dom.spec.whatwg.org/#nodeiterator-pre-removing-steps>
    pub(crate) fn pre_remove_steps(&self, no_gc: &NoGC, root: &Node, removed: &Node) {
        if let Some((node, before)) = Self::adjust(
            no_gc,
            root,
            removed,
            &self.reference_node.get(),
            self.pointer_before_reference_node.get(),
        ) {
            self.reference_node.set(&node);
            self.pointer_before_reference_node.set(before);
        }

        // A filter can remove its own candidate or an ancestor. The public
        // reference still describes the last accepted position during filtering.
        if let Some(candidate) = self.candidate.get()
            && let Some((node, before)) = Self::adjust(
            no_gc,
                root,
                removed,
                &candidate,
                self.pointer_before_candidate.get(),
            )
        {
            self.candidate.set(Some(&node));
            self.pointer_before_candidate.set(before);
        }
    }

    /// <https://dom.spec.whatwg.org/#interface-nodeiterator>
    fn adjust(
        no_gc: &NoGC,
        root: &Node,
        removed: &Node,
        reference: &Node,
        before: bool,
    ) -> Option<(DomRoot<Node>, bool)> {
        // The caller visits only roots strictly above the removed node.
        if !removed.is_inclusive_ancestor_of(no_gc, reference) {
            return None;
        }

        if before
            && let Some(next) = removed
                .following_nodes(root, ShadowIncluding::No)
                .next_skipping_children()
        {
            return Some((next, true));
        }

        // A previous sibling's last descendant, or the parent if there
        // is no previous sibling. Do not run the iterator's node filter.
        let previous = removed
            .preceding_nodes(root)
            .next()
            .expect("A non-root node has a parent within the iterator's root");
        Some((previous, false))
    }
}

enum Direction {
    Next,
    Previous,
}

impl NodeIterator {
    fn new_inherited(
        root_node: &Node,
        what_to_show: u32,
        node_filter: Option<RootedCallback<NodeFilter>>,
    ) -> NodeIterator {
        NodeIterator {
            reflector_: Reflector::new(),
            root_node: Dom::from_ref(root_node),
            cursor: Rc::new(NodeIteratorCursor {
                reference_node: MutDom::new(root_node),
                pointer_before_reference_node: Cell::new(true),
                candidate: Default::default(),
                pointer_before_candidate: Cell::new(false),
            }),
            what_to_show,
            filter: match node_filter {
                None => Filter::None,
                Some(callback) => Filter::Callback(callback.to_traced()),
            },
            active: Cell::new(false),
        }
    }

    pub(crate) fn new_with_filter(
        cx: &mut JSContext,
        document: &Document,
        root_node: &Node,
        what_to_show: u32,
        node_filter: Option<RootedCallback<NodeFilter>>,
    ) -> DomRoot<NodeIterator> {
        let iterator = reflect_dom_object(
            cx,
            Box::new(NodeIterator::new_inherited(
                root_node,
                what_to_show,
                node_filter,
            )),
            document.window(),
        );
        root_node.register_node_iterator(&iterator.cursor);
        iterator
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        document: &Document,
        root_node: &Node,
        what_to_show: u32,
        node_filter: Option<RootedCallback<NodeFilter>>,
    ) -> DomRoot<NodeIterator> {
        NodeIterator::new_with_filter(cx, document, root_node, what_to_show, node_filter)
    }
}

impl NodeIteratorMethods<crate::DomTypeHolder> for NodeIterator {
    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-root>
    fn Root(&self) -> DomRoot<Node> {
        DomRoot::from_ref(&*self.root_node)
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-whattoshow>
    fn WhatToShow(&self) -> u32 {
        self.what_to_show
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-filter>
    fn GetFilter(&self, cx: &JSContext) -> Option<RootedCallback<NodeFilter>> {
        match self.filter {
            Filter::None => None,
            Filter::Callback(ref nf) => Some(nf.root(cx)),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-referencenode>
    fn ReferenceNode(&self) -> DomRoot<Node> {
        self.cursor.reference_node.get()
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-pointerbeforereferencenode>
    fn PointerBeforeReferenceNode(&self) -> bool {
        self.cursor.pointer_before_reference_node.get()
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-nextnode>
    fn NextNode(&self, cx: &mut JSContext) -> Fallible<Option<DomRoot<Node>>> {
        self.traverse(cx, Direction::Next)
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-previousnode>
    fn PreviousNode(&self, cx: &mut JSContext) -> Fallible<Option<DomRoot<Node>>> {
        self.traverse(cx, Direction::Previous)
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-detach>
    fn Detach(&self) {
        // This method intentionally left blank.
    }
}

impl NodeIterator {
    /// <https://dom.spec.whatwg.org/#concept-nodeiterator-traverse>
    fn traverse(
        &self,
        cx: &mut JSContext,
        direction: Direction,
    ) -> Fallible<Option<DomRoot<Node>>> {
        let cursor = &self.cursor;
        let mut node = cursor.reference_node.get();
        let mut before = cursor.pointer_before_reference_node.get();

        loop {
            let candidate = match direction {
                Direction::Next if !before => node
                    .following_nodes(&self.root_node, ShadowIncluding::No)
                    .next(),
                Direction::Previous if before => node.preceding_nodes(&self.root_node).next(),
                _ => Some(node),
            };
            let Some(candidate) = candidate else {
                return Ok(None);
            };

            // Step 1 of filtering. A recursive call must not overwrite the
            // candidate belonging to the outer filter.
            if self.active.get() {
                return Err(Error::InvalidState(Some(
                    "Node iterator cannot be active".into(),
                )));
            }
            cursor.candidate.set(Some(&candidate));
            cursor
                .pointer_before_candidate
                .set(matches!(direction, Direction::Previous));
            let result = self.accept_node(cx, &candidate);

            // Clear the candidate even on exceptions. Resume from its adjusted
            // position but return the actual node passed to the filter.
            node = cursor
                .candidate
                .take()
                .expect("Filtering preserves a candidate");
            before = cursor.pointer_before_candidate.get();
            if result? == NodeFilterConstants::FILTER_ACCEPT {
                cursor.reference_node.set(&node);
                cursor.pointer_before_reference_node.set(before);
                return Ok(Some(candidate));
            }
        }
    }

    /// <https://dom.spec.whatwg.org/#concept-node-filter>
    fn accept_node(&self, cx: &mut JSContext, node: &Node) -> Fallible<u16> {
        // Step 2.
        let n = node.NodeType() - 1;
        // Step 3.
        if (self.what_to_show & (1 << n)) == 0 {
            return Ok(NodeFilterConstants::FILTER_SKIP);
        }

        match self.filter {
            // Step 4.
            Filter::None => Ok(NodeFilterConstants::FILTER_ACCEPT),
            Filter::Callback(ref callback) => {
                // Step 5.
                self.active.set(true);
                // Step 6.
                let result = callback.AcceptNode_(cx, self, node, Rethrow);
                // Step 7.
                self.active.set(false);
                // Step 8.
                result
            },
        }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) enum Filter {
    None,
    Callback(TracedCallback<NodeFilter>),
}

impl OwnerWindow<crate::DomTypeHolder> for NodeIterator {}
