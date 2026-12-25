/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Scrolls with the mouse wheel. A page that can prevent it gets asked first, but a page that is
//! busy with something else does not hold up the scrolling for long.

use std::time::{Duration, Instant};

use embedder_traits::{InputEventId, WebViewPoint, WheelEvent};
use rustc_hash::FxHashMap;
use servo_base::id::WebViewId;
use servo_config::pref;
use webrender_api::units::DeviceVector2D;

use crate::painter::Painter;
use crate::refresh_driver::RefreshDriverObserver;
use crate::webview_renderer::WebViewRenderer;

/// How long a page may take to say whether it prevents a wheel event.
const LONGEST_WAIT: Duration = Duration::from_millis(100);
/// After this time, about two thirds of the way are done.
const GLIDE: f32 = 0.045;

#[derive(Default)]
pub(crate) struct WheelScroll {
    /// Events that script did not answer yet.
    waiting: FxHashMap<InputEventId, (Instant, WheelEvent)>,
    /// How far there is still to scroll, and where the mouse was.
    left: DeviceVector2D,
    point: Option<WebViewPoint>,
    last_step: Option<Instant>,
    observing: bool,
}

impl WheelScroll {
    pub(crate) fn wait_for_script(&mut self, id: InputEventId, event: WheelEvent) {
        self.waiting.insert(id, (Instant::now(), event));
    }

    pub(crate) fn answered(&mut self, id: InputEventId, prevented: bool) {
        if let Some((_, event)) = self.waiting.remove(&id) &&
            !prevented
        {
            self.scroll(event);
        }
    }

    pub(crate) fn scroll(&mut self, event: WheelEvent) {
        // A scroll delta for a wheel event is the inverse of the wheel delta.
        let delta = DeviceVector2D::new(-event.delta.x as f32, -event.delta.y as f32);
        // Turning around counts at once.
        if self.left.dot(delta) < 0. {
            self.left = DeviceVector2D::zero();
        }
        self.left += delta;
        self.point = Some(event.point);
    }

    fn has_work(&self) -> bool {
        self.left != DeviceVector2D::zero() || !self.waiting.is_empty()
    }

    /// Whether frames have to be observed from now on.
    pub(crate) fn start_observing(&mut self) -> bool {
        let start = !self.observing && self.has_work();
        self.observing |= start;
        start
    }

    pub(crate) fn keep_observing(&mut self) -> bool {
        self.observing = self.has_work();
        self.observing
    }

    /// The distance to scroll in the frame that starts now.
    pub(crate) fn next_step(&mut self, now: Instant) -> Option<(DeviceVector2D, WebViewPoint)> {
        // While the page is busy, later events do not wait either.
        if self
            .waiting
            .values()
            .any(|(since, _)| now.duration_since(*since) >= LONGEST_WAIT)
        {
            let events: Vec<_> = self.waiting.drain().map(|(_, (_, event))| event).collect();
            events.into_iter().for_each(|event| self.scroll(event));
        }
        if self.left == DeviceVector2D::zero() {
            self.last_step = None;
            return None;
        }
        let elapsed = self
            .last_step
            .replace(now)
            .map_or(1. / 60., |last| (now - last).as_secs_f32());
        let mut step = self.left * (1. - (-elapsed / GLIDE).exp());
        if !pref!(gfx_smooth_wheel_scrolling_enabled) || (self.left - step).length() < 1. {
            step = self.left;
            self.last_step = None;
        }
        self.left -= step;
        Some((step, self.point?))
    }
}

pub(crate) struct WheelRefreshDriverObserver {
    pub webview_id: WebViewId,
}

impl RefreshDriverObserver for WheelRefreshDriverObserver {
    fn frame_started(&self, painter: &mut Painter) -> bool {
        painter
            .webview_renderer_mut(self.webview_id)
            .is_some_and(WebViewRenderer::update_wheel_scroll_at_new_frame_start)
    }
}

#[cfg(test)]
mod test {
    use embedder_traits::{InputEvent, WheelDelta, WheelMode};
    use euclid::Point2D;

    use super::*;

    fn wheel(y: f64) -> WheelEvent {
        let delta = WheelDelta {
            x: 0.,
            y,
            z: 0.,
            mode: WheelMode::DeltaPixel,
        };
        WheelEvent::new(delta, WebViewPoint::Page(Point2D::zero()), Default::default())
    }

    #[test]
    fn scrolls_the_whole_way_unless_prevented() {
        let mut preferences = servo_config::prefs::get().clone();
        preferences.gfx_smooth_wheel_scrolling_enabled = true;
        servo_config::prefs::set(preferences);
        let mut scroll = WheelScroll::default();
        let start = Instant::now();
        let id = |event| embedder_traits::InputEventAndId::from(InputEvent::Wheel(event)).id;

        // Without a listener it starts with the next frame and ends soon.
        scroll.scroll(wheel(-100.));
        assert!(scroll.start_observing() && !scroll.start_observing());
        let mut way = 0.;
        for frame in 1..40 {
            let Some((step, _)) = scroll.next_step(start + Duration::from_millis(16 * frame))
            else {
                break;
            };
            assert!(step.y > 0. && step.y < 50.);
            way += step.y;
        }
        assert!((way - 100.).abs() < 0.01, "{way}");
        assert!(!scroll.keep_observing());

        // One that a page prevents does nothing.
        let (event, now) = (wheel(-100.), Instant::now());
        let prevented = id(event);
        scroll.wait_for_script(prevented, event);
        assert!(scroll.next_step(now).is_none() && scroll.keep_observing());
        scroll.answered(prevented, true);
        assert!(!scroll.keep_observing());

        // A busy page is not waited for, and its late answer does not count.
        let late = id(event);
        scroll.wait_for_script(late, event);
        assert!(scroll.next_step(now + Duration::from_millis(500)).is_some());
        let left = scroll.left;
        scroll.answered(late, true);
        scroll.answered(late, false);
        assert_eq!(scroll.left, left);
    }
}
