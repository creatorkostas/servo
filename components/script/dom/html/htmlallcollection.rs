/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{local_name, ns};
use js::context::{JSContext, NoGC};
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLAllCollectionBinding::HTMLAllCollectionMethods;
use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::codegen::UnionTypes::HTMLCollectionOrElement;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::{CollectionFilter, HTMLCollection};
use crate::dom::node::Node;
use crate::dom::window::Window;

/// <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface>
///
/// The [[IsHTMLDDA]] internal slot comes from the class that the generated bindings
/// give to the reflector, see `script_bindings::wrap::emulates_undefined_proxy_class`.
#[dom_struct]
pub(crate) struct HTMLAllCollection {
    reflector_: Reflector,
    /// Every element of the document, in tree order.
    elements: Dom<HTMLCollection>,
}

impl HTMLAllCollection {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        root: &Node,
    ) -> DomRoot<HTMLAllCollection> {
        let elements = HTMLCollection::new_with_filter_fn(cx, window, root, |_, _| true);
        reflect_dom_object(
            cx,
            Box::new(HTMLAllCollection {
                reflector_: Reflector::new(),
                elements: Dom::from_ref(&*elements),
            }),
            window,
        )
    }

    /// The `name` attribute of an ["all"-named element].
    ///
    /// ["all"-named element]: https://html.spec.whatwg.org/multipage/#all-named-elements
    fn all_name(element: &Element) -> Option<Atom> {
        if *element.namespace() != ns!(html) ||
            !matches!(
                *element.local_name(),
                local_name!("a") |
                    local_name!("button") |
                    local_name!("embed") |
                    local_name!("form") |
                    local_name!("frame") |
                    local_name!("frameset") |
                    local_name!("iframe") |
                    local_name!("img") |
                    local_name!("input") |
                    local_name!("map") |
                    local_name!("meta") |
                    local_name!("object") |
                    local_name!("select") |
                    local_name!("textarea")
            )
        {
            return None;
        }
        element.get_name()
    }
}

impl HTMLAllCollectionMethods<crate::DomTypeHolder> for HTMLAllCollection {
    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.elements.Length(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-get-all-indexed>
    fn IndexedGetter(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.elements.Item(cx, index)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-htmlallcollection-item>
    fn Item(
        &self,
        cx: &mut JSContext,
        name_or_index: Option<DOMString>,
    ) -> Option<HTMLCollectionOrElement> {
        // Step 1. If nameOrIndex was not provided, return null.
        let name_or_index = name_or_index?;

        // Step 2. Return the result of getting the "all"-indexed or named element(s) from this,
        // given nameOrIndex.
        let index = {
            let string = name_or_index.str();
            string
                .parse::<u32>()
                .ok()
                .filter(|index| *index != u32::MAX && index.to_string() == *string)
        };
        match index {
            Some(index) => self
                .IndexedGetter(cx, index)
                .map(HTMLCollectionOrElement::Element),
            None => self.NamedItem(cx, name_or_index),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-get-all-named>
    fn NamedItem(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        #[derive(JSTraceable, MallocSizeOf)]
        struct AllNamedFilter {
            #[no_trace]
            name: Atom,
        }
        impl CollectionFilter for AllNamedFilter {
            fn filter(&self, element: &Element, _root: &Node) -> bool {
                element.get_id().is_some_and(|id| id == self.name) ||
                    HTMLAllCollection::all_name(element).is_some_and(|name| name == self.name)
            }
        }

        // Step 1. If name is the empty string, return null.
        if name.is_empty() {
            return None;
        }

        // Step 2. Let subCollection be an HTMLCollection object rooted at the same Document as
        // collection, whose filter matches only elements that are either "all"-named elements
        // with a name attribute equal to name, or elements with an ID equal to name.
        let filter = AllNamedFilter {
            name: Atom::from(name),
        };
        let sub_collection = HTMLCollection::new(
            cx,
            self.global().as_window(),
            &self.elements.root_node(),
            Box::new(filter),
        );

        // Step 3. If there is exactly one element in subCollection, then return that element.
        // Step 4. Otherwise, if subCollection is empty, return null.
        // Step 5. Otherwise, return subCollection.
        let first = sub_collection.Item(cx, 0)?;
        if sub_collection.Item(cx, 1).is_none() {
            return Some(HTMLCollectionOrElement::Element(first));
        }
        Some(HTMLCollectionOrElement::HTMLCollection(sub_collection))
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-get-all-named>
    fn NamedGetter(&self, cx: &mut JSContext, name: DOMString) -> Option<HTMLCollectionOrElement> {
        self.NamedItem(cx, name)
    }

    /// <https://html.spec.whatwg.org/multipage/#the-htmlallcollection-interface:supported-property-names>
    fn SupportedPropertyNames(&self, no_gc: &NoGC) -> Vec<DOMString> {
        let mut result = vec![];
        for element in self.elements.elements_iter(no_gc) {
            for name in [element.get_id(), Self::all_name(&element)]
                .into_iter()
                .flatten()
            {
                let name = TracedDOMString::from(name).root();
                if !name.is_empty() && !result.contains(&name) {
                    result.push(name);
                }
            }
        }
        result
    }
}
