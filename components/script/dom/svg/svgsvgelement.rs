/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use atomic_refcell::AtomicRefCell;
use base64::Engine as _;
use cssparser::Parser;
use dom_struct::dom_struct;
use euclid::{Point2D, Rect, Size2D};
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::SVGElementData;
use servo_url::ServoUrl;
use style::attr::{AttrValue, parse_double};
use style::parser::ParserContext;
use style::str::char_is_whitespace;
use style::stylesheets::Origin;
use style::values::specified::LengthPercentage;
use style_traits::{CSSPixel, ParsingMode};
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::console::Console;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    ChildrenMutation, CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext,
};
use crate::dom::svg::svggeometry;
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    viewbox_ratio: Cell<Option<f32>>,
    // The XML source of subtree rooted at this SVG element, serialized into
    // a base64 encoded `data:` url. This is cached to avoid recomputation
    // on each layout and must be invalidated when the subtree changes.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<ServoUrl, ()>>>,
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            viewbox_ratio: Default::default(),
            cached_serialized_data_url: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_weak_referenceable_node_with_proto(
            cx,
            Rc::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    pub(crate) fn has_cached_source(&self) -> bool {
        self.cached_serialized_data_url.borrow().is_some()
    }

    /// Returns whether the paint source changed.
    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut JSContext) -> bool {
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = Node::clone(
            cx,
            self.upcast(),
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            return self.update_serialized_source(cx.no_gc(), Err(()));
        }

        if servo_config::pref!(dom_svg_basic_geometry_enabled) {
            self.apply_geometry_style_to_clone(cx, &cloned_node);
        }
        self.process_use_elements(cx, &cloned_node);

        let Ok(xml_source) = cloned_node.xml_serialize(TraversalScope::IncludeNode) else {
            return self.update_serialized_source(cx.no_gc(), Err(()));
        };

        let xml_source: String = xml_source.into();
        let base64_encoded_source = base64::engine::general_purpose::STANDARD.encode(xml_source);
        let data_url = format!("data:image/svg+xml;base64,{base64_encoded_source}");
        let source = ServoUrl::parse(&data_url).map_err(|error| {
            error!("Unable to parse serialized SVG data url: {error}");
        });
        self.update_serialized_source(cx.no_gc(), source)
    }

    fn update_serialized_source(&self, no_gc: &NoGC, source: Result<ServoUrl, ()>) -> bool {
        if self.cached_serialized_data_url.borrow().as_ref() == Some(&source) {
            return false;
        }
        if self.has_cached_source() {
            self.invalidate_cached_serialized_subtree_and_rasterization_result(no_gc);
        }
        *self.cached_serialized_data_url.borrow_mut() = Some(source);
        true
    }

    fn apply_geometry_style_to_clone(&self, cx: &mut JSContext, cloned_node: &Node) {
        if let Some(viewport) = self
            .owner_window()
            .inline_svg_viewport_without_reflow(self.upcast())
        {
            let clone = cloned_node.downcast::<Element>().unwrap();
            for (name, dimension) in [
                (local_name!("width"), viewport.content.width()),
                (local_name!("height"), viewport.content.height()),
            ] {
                clone.set_attribute(
                    cx,
                    &name,
                    AttrValue::String(dimension.to_f64_px().to_string()),
                );
            }
            if self
                .upcast::<Element>()
                .style_without_reflow()
                .is_some_and(|style| !style.get_box().transform.0.is_empty())
            {
                // CSS layout projects the outer SVG image. Applying its CSS
                // transform inside the SVG renderer would apply it twice.
                Self::append_geometry_style(cx, clone, "transform:matrix(1,0,0,1,0,0);");
            }
        }
        let originals = self
            .upcast::<Node>()
            .traverse_preorder(ShadowIncluding::No)
            .skip(1);
        let copies = cloned_node.traverse_preorder(ShadowIncluding::No).skip(1);
        for (original, copy) in originals.zip(copies) {
            let (Some(element), Some(clone)) =
                (original.downcast::<Element>(), copy.downcast::<Element>())
            else {
                continue;
            };
            if element.namespace() != &ns!(svg)
                || !matches!(
                    &**element.local_name(),
                    "svg" | "g" | "a" | "rect" | "circle" | "ellipse"
                )
            {
                continue;
            }
            for (name, value) in svggeometry::shape_attributes(element) {
                clone.set_attribute(cx, &LocalName::from(name), AttrValue::String(value));
            }
            let mut declarations = svggeometry::transform_declaration(element).unwrap_or_default();
            if svggeometry::is_display_none(element) == Some(true) {
                declarations.push_str("display:none;");
            }
            if !declarations.is_empty() {
                Self::append_geometry_style(cx, clone, &declarations);
            }
        }
    }

    fn append_geometry_style(cx: &mut JSContext, clone: &Element, declarations: &str) {
        let name = local_name!("style");
        let existing = clone
            .get_attribute_string_value_with_namespace(&ns!(), &name)
            .unwrap_or_default();
        // The SVG image parser stops at an empty first declaration.
        let existing = existing.trim_start_matches(|c: char| c == ';' || c.is_ascii_whitespace());
        let style = if existing.is_empty() {
            declarations.to_owned()
        } else {
            format!("{existing};{declarations}")
        };
        clone.set_attribute(cx, &name, AttrValue::String(style));
    }

    fn process_use_elements(&self, cx: &mut JSContext, root_node: &Node) {
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(element) = node.downcast::<Element>() &&
                element.local_name() == &local_name!("use")
            {
                self.process_single_use_element(cx, element, root_node)
            }
        }
    }

    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        root_node: &Node,
    ) {
        let href = use_element.get_string_attribute(&local_name!("href"));
        let Some(id_string) = href.str().strip_prefix("#").map(DOMString::from) else {
            return;
        };

        let document = self.upcast::<Node>().owner_doc();
        let Some(referenced_element) = document.GetElementById(cx, id_string) else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        };

        // Don't use this node if it already exists within the same `<svg>` element.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            return;
        };

        let cloned_node = Node::clone(
            cx,
            referenced_node,
            None,
            CloneChildrenFlag::CloneChildren,
            None,
        );
        let _ = root_node.AppendChild(cx, &cloned_node);
    }

    fn invalidate_cached_serialized_subtree_and_rasterization_result(&self, no_gc: &NoGC) {
        let owner_window = self.owner_window();
        owner_window
            .image_cache()
            .evict_rasterized_image(&self.uuid);
        if let Some(Ok(url)) = &*self.cached_serialized_data_url.borrow() {
            owner_window.layout_mut().remove_cached_image(url);
            owner_window.image_cache().evict_completed_image(
                url,
                owner_window.origin().immutable(),
                &None,
            );
        }

        *self.cached_serialized_data_url.borrow_mut() = None;
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
    }

    /// <https://www.w3.org/TR/SVG11/coords.html#ViewBoxAttribute>
    pub fn ratio_from_view_box(&self, view_box: Option<&DOMString>) -> Option<f32> {
        let Rect { size, .. } = parse_view_box(&view_box?.str())?;
        if size.width == 0.0 || size.height == 0.0 {
            return None;
        }
        if size.width < 0.0 || size.height < 0.0 {
            Console::error_to_console(
                &self.global(),
                "ViewBox does not have valid dimension".into(),
            );
            return None;
        }

        Some(size.width as f32 / size.height as f32)
    }

    pub(crate) fn geometry_view_box(&self) -> Option<Rect<f64, CSSPixel>> {
        let value = self
            .upcast::<Element>()
            .get_attribute_string_value_with_namespace(&ns!(), &local_name!("viewBox"))?;
        parse_view_box(&value).filter(|rect| rect.width() >= 0.0 && rect.height() >= 0.0)
    }
}

fn parse_view_box(value: &str) -> Option<Rect<f64, CSSPixel>> {
    let mut values = value
        .split(|c| char_is_whitespace(c) || c == ',')
        .filter(|part| !part.is_empty())
        .map(|part| parse_double(part).ok().filter(|value| value.is_finite()));
    let x = values.next()??;
    let y = values.next()??;
    let width = values.next()??;
    let height = values.next()??;
    values
        .next()
        .is_none()
        .then(|| Rect::new(Point2D::new(x, y), Size2D::new(width, height)))
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        let view_box_ratio = self.unsafe_get().viewbox_ratio.get();
        SVGElementData {
            source: self
                .unsafe_get()
                .cached_serialized_data_url
                .borrow()
                .clone(),
            width,
            height,
            view_box_ratio,
            svg_id,
        }
    }
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },

            local_name!("viewBox") => {
                let viewbox_ratio = self.ratio_from_view_box(Some(&value));
                self.viewbox_ratio.set(viewbox_ratio);
                self.super_type()
                    .unwrap()
                    .parse_plain_attribute(name, value)
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(super_type) = self.super_type() {
            super_type.children_changed(cx, mutation);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }
}
