/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! In-process embedder recording. Read trusted DOM events directly, before
//! dispatch to page listeners. No script binding or console message can add a step.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use js::context::NoGC;
use keyboard_types::{Key, NamedKey};
use serde_json::{Value, json};
use servo_base::id::WebViewId;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLLabelElementBinding::HTMLLabelElementMethods;
use crate::dom::bindings::codegen::Bindings::{
    ElementBinding::ElementMethods, HTMLInputElementBinding::HTMLInputElementMethods,
    HTMLTextAreaElementBinding::HTMLTextAreaElementMethods, NodeBinding::NodeMethods,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::element::Element;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::form_controls::htmlinputelement::HTMLInputElement;
use crate::dom::html::form_controls::htmllabelelement::HTMLLabelElement;
use crate::dom::html::form_controls::htmlselectelement::HTMLSelectElement;
use crate::dom::html::form_controls::htmltextareaelement::HTMLTextAreaElement;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::types::KeyboardEvent;

type Callback = Arc<dyn Fn(Value) + Send + Sync>;
static RECORDING: AtomicBool = AtomicBool::new(false);
static RECORDERS: LazyLock<Mutex<HashMap<WebViewId, Callback>>> = LazyLock::new(Default::default);

/// Drop the guard when recording ends or the view closes.
pub struct InteractionRecorder(WebViewId);
impl InteractionRecorder {
    pub fn start(id: WebViewId, report: impl Fn(Value) + Send + Sync + 'static) -> Self {
        let mut recorders = RECORDERS.lock().unwrap();
        recorders.insert(id, Arc::new(report));
        RECORDING.store(true, Ordering::Release);
        Self(id)
    }
}
impl Drop for InteractionRecorder {
    fn drop(&mut self) {
        let mut recorders = RECORDERS.lock().unwrap();
        recorders.remove(&self.0);
        RECORDING.store(!recorders.is_empty(), Ordering::Release);
    }
}

fn attr(element: &Element, key: &str) -> String {
    element
        .GetAttribute(key.into())
        .unwrap_or_default()
        .to_string()
}

fn text(node: &Node) -> String {
    node.GetTextContent()
        .unwrap_or_default()
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn name(element: &Element, no_gc: &NoGC, labels: &HashMap<DomRoot<HTMLElement>, String>) -> String {
    let node = element.upcast::<Node>();
    let mut label = attr(element, "aria-label");
    if label.is_empty() {
        label = attr(element, "aria-labelledby")
            .split_whitespace()
            .filter_map(|id| node.owner_doc().get_element_by_id(no_gc, &Atom::from(id)))
            .map(|e| text(e.upcast()))
            .collect::<Vec<_>>()
            .join(" ");
    }
    if label.is_empty()
        && let Some(html) = element.downcast::<HTMLElement>()
        && let Some(first) = labels.get(&DomRoot::from_ref(html))
    {
        label = first.clone();
    }
    if label.is_empty() && !matches!(&**element.local_name(), "select" | "textarea" | "input") {
        label = text(node);
    }
    if label.is_empty()
        && matches!(
            attr(element, "type").as_str(),
            "submit" | "button" | "reset"
        )
    {
        label = attr(element, "value");
    }
    if label.is_empty() {
        label = ["placeholder", "title", "name", "alt"]
            .iter()
            .map(|key| attr(element, key))
            .find(|s| !s.is_empty())
            .unwrap_or_default();
    }
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(72)
        .collect()
}

fn control(e: &Element) -> bool {
    matches!(
        &**e.local_name(),
        "a" | "button" | "input" | "select" | "textarea" | "summary"
    ) || e.GetAttribute("onclick".into()).is_some()
        || matches!(
            attr(e, "role").as_str(),
            "button" | "checkbox" | "link" | "radio" | "tab" | "menuitem" | "switch"
        )
}

pub(crate) fn observe(event: &Event, target: &EventTarget, no_gc: &NoGC) {
    if !RECORDING.load(Ordering::Acquire) {
        return;
    }
    let kind = event.type_();
    if !matches!(&*kind, "click" | "input" | "change" | "keydown") {
        return;
    }
    let Some(node) = target.downcast::<Node>() else {
        return;
    };
    let doc = node.owner_doc();
    let report = RECORDERS.lock().unwrap().get(&doc.webview_id()).cloned();
    let Some(report) = report else { return };
    let Some(item) = node
        .inclusive_ancestors(ShadowIncluding::Yes)
        .find(|n| n.downcast::<Element>().is_some_and(control))
    else {
        return;
    };
    let element = item.downcast::<Element>().unwrap();
    let input = element.downcast::<HTMLInputElement>();
    let textarea = element.downcast::<HTMLTextAreaElement>();
    let select = element.downcast::<HTMLSelectElement>();
    let ty = input.map(|e| e.Type().to_string()).unwrap_or_default();
    let field = textarea.is_some()
        || select.is_some()
        || (input.is_some()
            && !matches!(
                ty.as_str(),
                "button" | "submit" | "reset" | "image" | "checkbox" | "radio" | "hidden"
            ));
    let action = match &*kind {
        "click" if !field => "click",
        "keydown"
            if input.is_some()
                && field
                && event
                    .downcast::<KeyboardEvent>()
                    .is_some_and(|k| k.key() == Key::Named(NamedKey::Enter)) =>
        {
            "press"
        },
        "input" | "change" if field => "fill",
        _ => return,
    };
    if ty == "file" {
        report(json!({"missed":"file"}));
        return;
    }
    let secret = ty == "password"
        || attr(element, "autocomplete")
            .to_ascii_lowercase()
            .split_whitespace()
            .any(|token| token.starts_with("cc-") || token == "one-time-code");
    // Index associated labels once, instead of scanning the entire document
    // for every preceding control with a possibly duplicate name.
    let mut labels = HashMap::new();
    for candidate in doc.upcast::<Node>().traverse_preorder(ShadowIncluding::Yes) {
        if let Some(label) = candidate.downcast::<HTMLLabelElement>()
            && let Some(control) = label.GetControl(no_gc)
        {
            labels.entry(control).or_insert_with(|| text(&candidate));
        }
    }
    let label = name(element, no_gc, &labels);
    if label.is_empty() {
        report(json!({"missed":"label"}));
        return;
    }
    let nth = doc
        .upcast::<Node>()
        .traverse_preorder(ShadowIncluding::Yes)
        .take_while(|n| **n != *item)
        .filter_map(|n| {
            n.downcast::<Element>()
                .filter(|e| {
                    control(e)
                        && (action != "fill"
                            || matches!(&**e.local_name(), "input" | "select" | "textarea"))
                })
                .map(|e| name(e, no_gc, &labels).eq_ignore_ascii_case(&label))
        })
        .filter(|same| *same)
        .count();
    let mut step = json!({"action":action,"did":{"name":label,"nth":nth,"secret":secret}});
    if action == "press" {
        step["text"] = json!("Enter");
    } else if action == "fill" && !secret {
        let value = if let Some(input) = input {
            input.Value().to_string()
        } else if let Some(area) = textarea {
            area.Value().to_string()
        } else {
            select
                .and_then(|s| s.selected_option(no_gc))
                .map(|o| text(o.upcast()))
                .unwrap_or_default()
        };
        step["text"] = json!(value);
    }
    report(step);
}
