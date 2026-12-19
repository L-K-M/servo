/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{local_name, ns};
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use style::str::char_is_whitespace;

use crate::dom::bindings::codegen::Bindings::DOMRectBinding::DOMRectMethods;
use crate::dom::bindings::codegen::Bindings::SVGAnimatedRectBinding::SVGAnimatedRectMethods;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::element::Element;
use crate::dom::geometry::domrect::DOMRect;
use crate::dom::geometry::domrectreadonly::DOMRectReadOnly;
use crate::dom::node::NodeTraits;

/// An `SVGAnimatedRect` reflecting the `viewBox` content attribute of an SVG
/// element. Servo does not animate attributes, so `animVal` always has the
/// values of `baseVal`.
#[dom_struct]
pub(crate) struct SVGAnimatedRect {
    reflector_: Reflector,
    element: Dom<Element>,
    base_val: MutNullableDom<DOMRect>,
    anim_val: MutNullableDom<DOMRectReadOnly>,
}

impl SVGAnimatedRect {
    fn new_inherited(element: &Element) -> SVGAnimatedRect {
        SVGAnimatedRect {
            reflector_: Reflector::new(),
            element: Dom::from_ref(element),
            base_val: Default::default(),
            anim_val: Default::default(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, element: &Element) -> DomRoot<SVGAnimatedRect> {
        reflect_dom_object(
            cx,
            Box::new(SVGAnimatedRect::new_inherited(element)),
            &*element.owner_window(),
        )
    }

    /// The rectangle of the element's `viewBox` attribute, which is the
    /// initial value (all zeros) when the attribute is missing or invalid.
    fn rect_of_attribute(&self) -> [f64; 4] {
        self.element
            .get_attribute_string_value_with_namespace(&ns!(), &local_name!("viewBox"))
            .and_then(|value| parse_view_box(&value))
            .unwrap_or_default()
    }

    /// Bring the objects handed out so far up to date with the new value of
    /// the `viewBox` attribute, or with its removal.
    pub(crate) fn attribute_changed(&self, value: Option<&str>) {
        let [x, y, width, height] = value.and_then(parse_view_box).unwrap_or_default();
        if let Some(base_val) = self.base_val.get() {
            base_val.set_rect(x, y, width, height);
        }
        if let Some(anim_val) = self.anim_val.get() {
            anim_val.set_x(x);
            anim_val.set_y(y);
            anim_val.set_width(width);
            anim_val.set_height(height);
        }
    }

    /// <https://svgwg.org/svg2-draft/types.html#TermReserialize>: a member of
    /// the `baseVal` object was set, so the `viewBox` attribute takes the
    /// object's value.
    pub(crate) fn reserialize(&self, cx: &mut JSContext, base_val: &DOMRect) {
        let value = format!(
            "{} {} {} {}",
            base_val.X(),
            base_val.Y(),
            base_val.Width(),
            base_val.Height()
        );
        // Parse the value as the element does for `setAttribute()`, which is
        // where an `svg` element learns the aspect ratio that layout uses.
        let value = self
            .element
            .parse_attribute(&ns!(), &local_name!("viewBox"), value.into());
        // Set the attribute in no namespace, which the object reflects, even
        // when an attribute in another namespace has the same local name.
        self.element.set_attribute_with_namespace(
            cx,
            local_name!("viewBox"),
            value,
            local_name!("viewBox"),
            ns!(),
            None,
        );
    }
}

impl SVGAnimatedRectMethods<crate::DomTypeHolder> for SVGAnimatedRect {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedRect__baseVal>
    fn BaseVal(&self, cx: &mut JSContext) -> DomRoot<DOMRect> {
        self.base_val.or_init(|| {
            let [x, y, width, height] = self.rect_of_attribute();
            let global = self.element.owner_global();
            DOMRect::new_reflecting_view_box(cx, &global, self, [x, y, width, height])
        })
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedRect__animVal>
    fn AnimVal(&self, cx: &mut JSContext) -> DomRoot<DOMRectReadOnly> {
        self.anim_val.or_init(|| {
            let [x, y, width, height] = self.rect_of_attribute();
            DOMRectReadOnly::new(cx, &self.element.owner_global(), None, x, y, width, height)
        })
    }
}

/// <https://svgwg.org/svg2-draft/coords.html#ViewBoxAttribute>: four numbers
/// separated by white space, a comma or both, of which the width and the
/// height must not be negative.
fn parse_view_box(value: &str) -> Option<[f64; 4]> {
    let mut rect = [0.; 4];
    let mut count = 0;
    for numbers_between_commas in value.split(',') {
        let numbers = numbers_between_commas
            .split(char_is_whitespace)
            .filter(|number| !number.is_empty());
        let count_before = count;
        for number in numbers {
            *rect.get_mut(count)? = parse_number(number)?;
            count += 1;
        }
        if count == count_before {
            // Nothing before, after or between two commas.
            return None;
        }
    }
    if count < 4 || rect[2] < 0. || rect[3] < 0. {
        return None;
    }
    Some(rect)
}

/// <https://svgwg.org/svg2-draft/types.html#DataTypeNumber>, correctly
/// rounded, so that a finite number written by
/// [`SVGAnimatedRect::reserialize`] reads back as the same value.
fn parse_number(number: &str) -> Option<f64> {
    // `f64::from_str` also takes words such as "inf" and "nan".
    if !number
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return None;
    }
    // It also takes "1." for one, where the grammar wants a digit after the point.
    let bytes = number.as_bytes();
    if (0..bytes.len())
        .any(|index| bytes[index] == b'.' && !bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
    {
        return None;
    }
    number
        .parse()
        .ok()
        .filter(|number: &f64| number.is_finite())
}
