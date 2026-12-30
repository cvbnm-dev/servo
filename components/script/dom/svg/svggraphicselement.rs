/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use app_units::Au;
use dom_struct::dom_struct;
use euclid::{Point2D, Rect, Size2D};
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use style::values::computed::{Display, Size};
use style_traits::CSSPixel;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::SVGGraphicsElementBinding::SVGGraphicsElementMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::geometry::domrect::DOMRect;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::svg::svggeometry;
use crate::dom::svg::svgsvgelement::SVGSVGElement;

struct BasicGeometry {
    bounds: Rect<Au, CSSPixel>,
    viewport: Rect<Au, CSSPixel>,
    svg: DomRoot<SVGSVGElement>,
    view_box: Option<Rect<f64, CSSPixel>>,
}

#[dom_struct]
pub(crate) struct SVGGraphicsElement {
    svgelement: SVGElement,
}

impl SVGGraphicsElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGraphicsElement {
        SVGGraphicsElement::new_inherited_with_state(
            ElementState::empty(),
            tag_name,
            prefix,
            document,
        )
    }

    pub(crate) fn new_inherited_with_state(
        state: ElementState,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGraphicsElement {
        SVGGraphicsElement {
            svgelement: SVGElement::new_inherited_with_state(state, tag_name, prefix, document),
        }
    }

    fn basic_geometry(&self, cx: &mut JSContext) -> Option<BasicGeometry> {
        let element = self.upcast::<Element>();
        let name = element.local_name();
        if !matches!(&**name, "rect" | "circle" | "ellipse") {
            return None;
        }

        // Inline SVG layout has a CSS box for the viewport. Child geometry
        // comes from SVG lengths resolved in that viewport's user units.
        let svg = self
            .upcast::<Node>()
            .ancestors()
            .find_map(|ancestor| ancestor.downcast::<SVGSVGElement>().map(DomRoot::from_ref))?;
        let viewport = svg.upcast::<Node>().content_box(cx)?;
        let view_box = svg.geometry_view_box();
        let basis = view_box.map_or(viewport.size, |view_box| {
            Size2D::new(
                Au::from_f64_px(view_box.width()),
                Au::from_f64_px(view_box.height()),
            )
        });
        let style = element.style_without_reflow()?;
        let svg_style = style.get_svg();
        let bounds = if *name == local_name!("rect") {
            let position = style.get_position();
            let dimension = |size: &Size, basis| match size {
                Size::LengthPercentage(length) => Some(length.to_used_value(basis)),
                Size::Auto => Some(Au(0)),
                _ => None,
            };
            Rect::new(
                Point2D::new(
                    svg_style.x.to_used_value(basis.width),
                    svg_style.y.to_used_value(basis.height),
                ),
                Size2D::new(
                    dimension(&position.width, basis.width)?,
                    dimension(&position.height, basis.height)?,
                ),
            )
        } else {
            let center = Point2D::<_, CSSPixel>::new(
                svg_style.cx.to_used_value(basis.width),
                svg_style.cy.to_used_value(basis.height),
            );
            let (rx, ry) = if *name == local_name!("circle") {
                let diagonal = basis.width.to_f64_px().hypot(basis.height.to_f64_px());
                let r = svg_style
                    .r
                    .to_used_value(Au::from_f64_px(diagonal / 2.0_f64.sqrt()));
                (r, r)
            } else {
                let rx = svg_style.rx.to_used_value(basis.width);
                let ry = svg_style.ry.to_used_value(basis.height);
                (rx.or(ry).unwrap_or(Au(0)), ry.or(rx).unwrap_or(Au(0)))
            };
            Rect::new(
                Point2D::new(center.x - rx, center.y - ry),
                Size2D::new(rx + rx, ry + ry),
            )
        };
        Some(BasicGeometry {
            bounds,
            viewport,
            svg,
            view_box,
        })
    }

    pub(crate) fn basic_shape_client_rect(&self, cx: &mut JSContext) -> Option<Rect<Au, CSSPixel>> {
        if let Some(geometry) = svggeometry::query(self.upcast(), cx) {
            return geometry.client.map(|rect| {
                Rect::new(
                    Point2D::new(
                        Au::from_f32_px(rect.origin.x),
                        Au::from_f32_px(rect.origin.y),
                    ),
                    Size2D::new(
                        Au::from_f32_px(rect.width()),
                        Au::from_f32_px(rect.height()),
                    ),
                )
            });
        }

        // The image renderer can omit shapes, including zero-area shapes.
        self.legacy_shape_client_rect(cx)
    }

    fn legacy_shape_client_rect(&self, cx: &mut JSContext) -> Option<Rect<Au, CSSPixel>> {
        let BasicGeometry {
            bounds,
            viewport,
            svg,
            view_box,
        } = self.basic_geometry(cx)?;
        // The replaced SVG box supplies a viewport rectangle, not an SVG
        // transform chain. Avoid deriving child coordinates from its AABB
        // when there is a transform or perspective in that chain.
        let mut within_viewport = true;
        for node in self
            .upcast::<Node>()
            .inclusive_ancestors(ShadowIncluding::Yes)
        {
            let Some(element) = node.downcast::<Element>() else {
                continue;
            };
            if element == svg.upcast::<Element>() {
                within_viewport = false;
            } else if within_viewport &&
                element != self.upcast::<Element>() &&
                !matches!(&**element.local_name(), "g" | "a")
            {
                return None;
            }
            let style = element.style_without_reflow()?;
            if style.get_box().display == Display::None
                || style.get_box().has_transform_or_perspective()
                || (element.is::<SVGElement>() && element.has_attribute(&local_name!("transform")))
            {
                return None;
            }
        }
        let Some(view_box) = view_box else {
            return Some(bounds.translate(viewport.origin.to_vector()));
        };
        if view_box.is_empty() {
            return None;
        }

        let width = viewport.width().to_f64_px();
        let height = viewport.height().to_f64_px();
        let sx = width / view_box.width();
        let sy = height / view_box.height();
        if !sx.is_finite() || !sy.is_finite() {
            return None;
        }
        let attribute = svg
            .upcast::<Element>()
            .get_attribute_string_value_with_namespace(&ns!(), &local_name!("preserveAspectRatio"))
            .unwrap_or_default();
        let mut tokens = attribute.split_ascii_whitespace();
        let mut align = tokens.next();
        if align == Some("defer") {
            align = tokens.next();
        }
        let (ax, ay) = match align {
            Some("none") => (0.0, 0.0),
            Some("xMinYMin") => (0.0, 0.0),
            Some("xMidYMin") => (0.5, 0.0),
            Some("xMaxYMin") => (1.0, 0.0),
            Some("xMinYMid") => (0.0, 0.5),
            Some("xMaxYMid") => (1.0, 0.5),
            Some("xMinYMax") => (0.0, 1.0),
            Some("xMidYMax") => (0.5, 1.0),
            Some("xMaxYMax") => (1.0, 1.0),
            _ => (0.5, 0.5),
        };
        let (sx, sy) = if align == Some("none") {
            (sx, sy)
        } else {
            let scale = if tokens.next() == Some("slice") {
                sx.max(sy)
            } else {
                sx.min(sy)
            };
            (scale, scale)
        };
        let left = ax * (width - view_box.width() * sx);
        let top = ay * (height - view_box.height() * sy);
        Some(Rect::new(
            Point2D::new(
                viewport.origin.x
                    + Au::from_f64_px(
                        left + (bounds.origin.x.to_f64_px() - view_box.origin.x) * sx,
                    ),
                viewport.origin.y
                    + Au::from_f64_px(top + (bounds.origin.y.to_f64_px() - view_box.origin.y) * sy),
            ),
            Size2D::new(
                Au::from_f64_px(bounds.width().to_f64_px() * sx),
                Au::from_f64_px(bounds.height().to_f64_px() * sy),
            ),
        ))
    }
}

impl SVGGraphicsElementMethods<crate::DomTypeHolder> for SVGGraphicsElement {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGraphicsElement__getBBox>
    fn GetBBox(&self, cx: &mut JSContext) -> Fallible<DomRoot<DOMRect>> {
        let bounds = svggeometry::query(self.upcast(), cx)
            .map(|geometry| geometry.local.cast())
            .or_else(|| {
                let bounds = self.basic_geometry(cx)?.bounds;
                Some(Rect::new(
                    Point2D::new(bounds.origin.x.to_f64_px(), bounds.origin.y.to_f64_px()),
                    Size2D::new(bounds.width().to_f64_px(), bounds.height().to_f64_px()),
                ))
            })
            .ok_or(Error::InvalidState(None))?;
        let window = self.upcast::<Element>().owner_window();
        Ok(DOMRect::new(
            cx,
            window.upcast(),
            bounds.origin.x,
            bounds.origin.y,
            bounds.width(),
            bounds.height(),
        ))
    }
}

impl VirtualMethods for SVGGraphicsElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }
}
