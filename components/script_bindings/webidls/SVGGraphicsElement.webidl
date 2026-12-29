/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://svgwg.org/svg2-draft/types.html#InterfaceSVGGraphicsElement
//dictionary SVGBoundingBoxOptions {
//  boolean fill = true;
//  boolean stroke = false;
//  boolean markers = false;
//  boolean clipped = false;
//};

[Exposed=Window, Abstract]
interface SVGGraphicsElement : SVGElement {
  //[SameObject] readonly attribute SVGAnimatedTransformList transform;

  [NewObject, Throws, Pref="dom_svg_basic_geometry_enabled"] DOMRect getBBox();
  //DOMMatrix? getCTM();
  //DOMMatrix? getScreenCTM();
};

//SVGGraphicsElement includes SVGTests;
