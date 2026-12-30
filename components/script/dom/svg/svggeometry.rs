/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fmt::Write;

use app_units::Au;
use euclid::{Rect, Size2D, Transform2D, Vector2D, rect};
use html5ever::{LocalName, local_name, ns};
use js::context::JSContext;
use style::properties::{LonghandId, PropertyDeclarationId};
use style::values::computed::Display;
use style_traits::CSSPixel;

use crate::dom::bindings::inheritance::Castable;
use crate::dom::element::Element;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svgsvgelement::SVGSVGElement;

pub(super) struct ShapeGeometry {
    pub local: Rect<f32, CSSPixel>,
    pub client: Option<Rect<f32, CSSPixel>>,
}

fn shape_properties(name: &LocalName) -> &'static [LonghandId] {
    match name {
        &local_name!("rect") => &[
            LonghandId::X,
            LonghandId::Y,
            LonghandId::Width,
            LonghandId::Height,
            LonghandId::Rx,
            LonghandId::Ry,
        ],
        &local_name!("circle") => &[LonghandId::Cx, LonghandId::Cy, LonghandId::R],
        &local_name!("ellipse") => &[
            LonghandId::Cx,
            LonghandId::Cy,
            LonghandId::Rx,
            LonghandId::Ry,
        ],
        _ => &[],
    }
}

/// Expose computed geometry as SVG attributes, which the image renderer's
/// SVG parser accepts for these lengths.
pub(super) fn shape_attributes(element: &Element) -> Vec<(&'static str, String)> {
    let Some(style) = element.style_without_reflow() else {
        return Vec::new();
    };
    shape_properties(element.local_name())
        .iter()
        .map(|&property| {
            (
                property.name(),
                style.computed_value_to_string(PropertyDeclarationId::Longhand(property)),
            )
        })
        .collect()
}

/// Use the same SVG transform conversion for painting and the geometry query.
/// The outer SVG's CSS transform belongs to its layout fragment.
pub(super) fn transform_declaration(element: &Element) -> Option<String> {
    let style = element.style_without_reflow()?;
    let mut declarations = String::new();
    let transform = &style.get_box().transform;
    if !transform.0.is_empty() {
        let (matrix, is_3d) = transform.to_transform_3d_matrix(None).ok()?;
        if is_3d {
            return None;
        }
        // The SVG parser takes a unitless matrix even when CSS lengths supplied
        // its translation.
        write!(
            declarations,
            "transform:matrix({},{},{},{},{},{});",
            matrix.m11, matrix.m12, matrix.m21, matrix.m22, matrix.m41, matrix.m42,
        )
        .unwrap();
        let origin = style
            .computed_value_to_string(PropertyDeclarationId::Longhand(LonghandId::TransformOrigin));
        write!(declarations, "transform-origin:{origin};").unwrap();
    }
    Some(declarations)
}

pub(super) fn is_display_none(element: &Element) -> Option<bool> {
    Some(element.style_without_reflow()?.get_box().display == Display::None)
}

fn write_attribute(svg: &mut String, name: &str, value: &str) {
    write!(svg, " {name}=\"").unwrap();
    for character in value.chars() {
        match character {
            '&' => svg.push_str("&amp;"),
            '<' => svg.push_str("&lt;"),
            '"' => svg.push_str("&quot;"),
            _ => svg.push(character),
        }
    }
    svg.push('"');
}

/// Run the image renderer's geometry conversion synchronously on the selected
/// node and its SVG ancestors. The private ID identifies this DOM node even if
/// it has no author ID or shares one with another element. The projected tree
/// has no resource references and uses the actual CSS viewport dimensions.
pub(super) fn query(element: &Element, cx: &mut JSContext) -> Option<ShapeGeometry> {
    if shape_properties(element.local_name()).is_empty() {
        return None;
    }
    let node = element.upcast::<Node>();
    let mut ancestors: Vec<_> = node
        .ancestors()
        .take_while(|ancestor| {
            ancestor
                .downcast::<Element>()
                .is_some_and(|element| element.namespace() == &ns!(svg))
        })
        .collect();
    ancestors.reverse();
    let outer = ancestors.first()?.downcast::<SVGSVGElement>()?;
    let window = node.owner_window();
    let viewport = window.inline_svg_viewport(cx, outer.upcast())?;
    let Size2D { width, height, .. } = viewport.content.size;
    if width <= Au(0) || height <= Au(0) {
        return None;
    }

    let mut svg = String::new();
    for ancestor in &ancestors {
        let ancestor = ancestor.downcast::<Element>()?;
        let name = ancestor.local_name();
        if !matches!(&**name, "svg" | "g" | "a") || is_display_none(ancestor)? {
            return None;
        }
        write!(svg, "<{name}").unwrap();
        let is_outer = ancestor == outer.upcast::<Element>();
        let attributes: &[&str] = if is_outer {
            write_attribute(&mut svg, "xmlns", "http://www.w3.org/2000/svg");
            write_attribute(&mut svg, "width", &width.to_f64_px().to_string());
            write_attribute(&mut svg, "height", &height.to_f64_px().to_string());
            if ancestor
                .style_without_reflow()?
                .get_box()
                .transform
                .0
                .is_empty()
            {
                &[
                    "viewBox",
                    "preserveAspectRatio",
                    "transform",
                    "transform-origin",
                ]
            } else {
                &["viewBox", "preserveAspectRatio"]
            }
        } else {
            &[
                "x",
                "y",
                "width",
                "height",
                "viewBox",
                "preserveAspectRatio",
                "transform",
                "transform-origin",
            ]
        };
        for &attribute in attributes {
            if let Some(value) = ancestor
                .get_attribute_string_value_with_namespace(&ns!(), &LocalName::from(attribute))
            {
                write_attribute(&mut svg, attribute, &value);
            }
        }
        if !is_outer {
            write_attribute(&mut svg, "style", &transform_declaration(ancestor)?);
        }
        svg.push('>');
    }

    let name = element.local_name();
    write!(svg, "<{name} id=\"shape\"").unwrap();
    for attribute in ["transform", "transform-origin"] {
        if let Some(value) =
            element.get_attribute_string_value_with_namespace(&ns!(), &LocalName::from(attribute))
        {
            write_attribute(&mut svg, attribute, &value);
        }
    }
    for (attribute, value) in shape_attributes(element) {
        write_attribute(&mut svg, attribute, &value);
    }
    write_attribute(&mut svg, "style", &transform_declaration(element)?);
    svg.push_str("/>");
    for ancestor in ancestors.iter().rev() {
        write!(svg, "</{}>", ancestor.downcast::<Element>()?.local_name()).unwrap();
    }

    let geometry = window
        .image_cache()
        .measure_svg_shape(svg.as_bytes(), "shape")?;
    let local = rect(
        geometry.bounds.x(),
        geometry.bounds.y(),
        geometry.bounds.width(),
        geometry.bounds.height(),
    );
    let matrix = geometry.to_viewport;
    let to_svg_viewport = Transform2D::new(
        matrix.sx, matrix.ky, matrix.kx, matrix.sy, matrix.tx, matrix.ty,
    );
    let client = (!is_display_none(element)?)
        .then(|| {
            to_svg_viewport
                .to_3d()
                .then_translate(
                    Vector2D::new(
                        viewport.content.origin.x.to_f32_px(),
                        viewport.content.origin.y.to_f32_px(),
                    )
                    .to_3d(),
                )
                .then(&viewport.to_client)
                .outer_transformed_rect(&local)
        })
        .flatten();
    Some(ShapeGeometry { local, client })
}
