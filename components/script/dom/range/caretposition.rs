/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::text::{AssumeUnder4GB, Utf16CodeUnits, Utf32CodeUnits};
use style::selector_parser::PseudoElement;

use crate::dom::bindings::codegen::Bindings::CaretPositionBinding::CaretPositionMethods;
use crate::dom::bindings::codegen::Bindings::DOMRectListBinding::DOMRectListMethods;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::CaretPositionFromPointOptions;
use crate::dom::bindings::codegen::Bindings::NodeBinding::{GetRootNodeOptions, NodeMethods};
use crate::dom::bindings::codegen::Bindings::RangeBinding::RangeMethods;
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::ShadowRootMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::document::Document;
use crate::dom::domrect::DOMRect;
use crate::dom::element::Element;
use crate::dom::html::form_controls::htmlinputelement::HTMLInputElement;
use crate::dom::html::form_controls::htmltextareaelement::HTMLTextAreaElement;
use crate::dom::html::form_controls::text_control::TextControlElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::range::Range;
use crate::dom::selection_range::RootedSelectionBoundary;
use crate::dom::shadowroot::shadowroot::ShadowRoot;

#[dom_struct]
pub(crate) struct CaretPosition {
    reflector_: Reflector,
    node: Dom<Node>,
    offset: u32,
}

fn is_text_control(node: &Node) -> bool {
    node.is::<HTMLTextAreaElement>()
        || node
            .downcast::<HTMLInputElement>()
            .is_some_and(HTMLInputElement::is_textual_or_password)
}

// The editor is an implementation detail. Only use it to measure a position in
// the current value. Never store its node or substitute the placeholder text.
fn editor_text(node: &Node) -> Option<DomRoot<Node>> {
    let root = node.downcast::<Element>()?.shadow_root()?;
    if !root.is_user_agent_widget() {
        return None;
    }
    root.upcast::<Node>()
        .traverse_preorder(ShadowIncluding::No)
        .find(|node| {
            node.implemented_pseudo_element() == Some(PseudoElement::ServoTextControlInnerEditor)
        })?
        .GetFirstChild()
}

impl CaretPosition {
    // No text fragment was hit. A point below the last line of a control
    // still represents the end of its value.
    pub(crate) fn control_end(node: &Node) -> Option<RootedSelectionBoundary> {
        let host = if is_text_control(node) {
            DomRoot::from_ref(node)
        } else {
            let root = node.containing_shadow_root()?;
            if !root.is_user_agent_widget() {
                return None;
            }
            DomRoot::upcast::<Node>(root.Host())
        };
        let text = editor_text(&host)?;
        Some(RootedSelectionBoundary::end_of(&text))
    }

    pub(crate) fn from_boundary(
        cx: &mut JSContext,
        document: &Document,
        hit: &Node,
        boundary: RootedSelectionBoundary,
        options: &CaretPositionFromPointOptions,
    ) -> Option<DomRoot<Self>> {
        let mut node = boundary.container;
        let mut offset = boundary.offset;
        loop {
            // The host may itself be a direct child of another shadow root.
            let root = node.GetRootNode(&GetRootNodeOptions::empty());
            let Some(shadow) = root.downcast::<ShadowRoot>() else {
                break;
            };
            if !shadow.is_user_agent_widget()
                && options.shadowRoots.iter().any(|allowed| {
                    root.is_shadow_including_inclusive_ancestor_of(allowed.upcast::<Node>())
                })
            {
                break;
            }

            let host = DomRoot::upcast::<Node>(shadow.Host());
            if shadow.is_user_agent_widget() && is_text_control(&host) {
                // A nearby control can be the closest text even when the
                // actual hit was outside it. That position is at the host
                // boundary and does not index the control's value.
                if !host.is_shadow_including_inclusive_ancestor_of(hit) ||
                    editor_text(&host).as_ref() != Some(&node)
                {
                    offset = 0;
                } else if let Some(input) = host.downcast::<HTMLInputElement>()
                    && input.is_password_field()
                {
                    // The masked editor contains one character per Unicode scalar.
                    offset = Utf32CodeUnits(offset)
                        .to_utf16_code_units_in(AssumeUnder4GB, &input.value_text().str())
                        .0;
                }
                node = host;
                continue;
            }

            offset = host.index();
            node = host.GetParentNode()?;
        }

        Some(reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                node: node.as_traced(),
                offset,
            }),
            document.window(),
        ))
    }
}

impl CaretPositionMethods<crate::DomTypeHolder> for CaretPosition {
    /// <https://drafts.csswg.org/cssom-view/#dom-caretposition-offsetnode>
    fn OffsetNode(&self) -> DomRoot<Node> {
        self.node.as_rooted()
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-caretposition-offset>
    fn Offset(&self) -> u32 {
        self.offset
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-caretposition-getclientrect>
    fn GetClientRect(&self, cx: &mut JSContext) -> Option<DomRoot<DOMRect>> {
        let mut offset = self.offset;
        let is_widget = is_text_control(&self.node);
        let node = if is_widget {
            if let Some(input) = self.node.downcast::<HTMLInputElement>()
                && input.is_password_field()
            {
                let value = input.value_text();
                let value = value.str();
                // A saved UTF-16 offset can outlive the value it indexed.
                if offset > Utf16CodeUnits::length_of(AssumeUnder4GB, &value).0 {
                    return None;
                }
                offset = Utf16CodeUnits(offset).to_utf32_code_units_in(&value).0;
            }
            editor_text(&self.node)?
        } else {
            self.node.as_rooted()
        };
        if offset > node.len() {
            return None;
        }
        let range = Range::new(cx, &node.owner_document(), &node, offset, &node, offset);
        if is_widget {
            range.GetClientRects(cx).Item(0)
        } else {
            Some(range.GetBoundingClientRect(cx))
        }
    }
}
