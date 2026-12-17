/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! WebView API unit tests.
mod common;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use dpi::PhysicalSize;
use embedder_traits::{RefreshDriver, UrlRequest};
use euclid::default::Size2D as UntypedSize2D;
use euclid::{Point2D, Size2D};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use http_body_util::combinators::BoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use image::RgbaImage;
use itertools::Itertools;
use net::test_util::{make_body, make_server, replace_host_table};
use servo::JSValue::Boolean;
use servo::profile_traits::mem::MemoryReportResult;
use servo::{
    CompositionEvent, CompositionState, CreateNewWebViewRequest, Cursor, EmbedderControl, ImeEvent,
    InputEvent, InputMethodType, JSValue, Key, KeyState, LoadStatus, MouseButton,
    MouseLeftViewportEvent,
    MouseMoveEvent, NamedKey, PrefValue, RenderingContext, Scroll, SimpleDialog, Theme, WebView,
    WebViewBuilder, WebViewDelegate, WebViewPoint, WebViewVector,
};
use servo_base::generic_channel::GenericCallback;
use servo_config::prefs::Preferences;
use servo_url::ServoUrl;
use surfman::{Error, Surface, SurfaceTexture};
use url::Url;
use webrender_api::units::{DeviceIntRect, DeviceIntSize, DevicePoint, DeviceVector2D};

use crate::common::{
    ServoTest, WebViewDelegateImpl, click_at_point, evaluate_javascript,
    show_webview_and_wait_for_rendering_to_be_ready, wait_for_webview_scene_to_be_up_to_date,
};

/// The size of the display lists WebRender is holding.
fn retained_display_list_bytes(servo_test: &ServoTest) -> usize {
    let report: Arc<Mutex<Option<MemoryReportResult>>> = Arc::default();
    let report_from_callback = report.clone();
    let callback = GenericCallback::new(move |result| {
        if let Ok(result) = result {
            *report_from_callback.lock().unwrap() = Some(result);
        }
    })
    .expect("Should be able to create a memory report callback");
    servo_test.servo().create_memory_report(callback);

    let waiting = report.clone();
    servo_test.spin(move || waiting.lock().unwrap().is_none());

    let result = report
        .lock()
        .unwrap()
        .take()
        .expect("Should have a memory report once the spin loop ends");
    result
        .results
        .iter()
        .flat_map(|process| process.reports.iter())
        .filter(|report| report.path == ["webrender", "display-list"])
        .map(|report| report.size)
        .sum()
}

#[test]
fn test_create_webview() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    servo_test.spin(move || !delegate.url_changed.get());

    let url = webview.url();
    assert!(url.is_some());
    assert_eq!(url.unwrap().to_string(), "about:blank");
}

#[test]
fn test_iframe_changes_preserve_every_scrolled_frame() {
    #[derive(Default)]
    struct ScrollFrameDelegate {
        recording: Cell<bool>,
        pixels: RefCell<Vec<image::Rgba<u8>>>,
    }

    impl WebViewDelegate for ScrollFrameDelegate {
        fn notify_new_frame_ready(&self, webview: WebView) {
            webview.paint();
            if !self.recording.get() {
                return;
            }

            let image = webview
                .rendering_context()
                .read_to_image(DeviceIntRect::from_size(DeviceIntSize::new(500, 500)))
                .expect("Should be able to read each painted frame");
            self.pixels.borrow_mut().push(*image.get_pixel(250, 250));
        }
    }

    let servo_test = ServoTest::new();
    let delegate = Rc::new(ScrollFrameDelegate::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
            <style>body{margin:0}div{height:1000px}iframe{position:fixed;left:-100px;\
            top:0;width:10px;height:10px}</style>\
            <div style='background:red'></div><div style='background:lime'></div>",
            )
            .unwrap(),
        )
        .build();
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    webview.notify_scroll_event(
        Scroll::Delta(WebViewVector::Device(DeviceVector2D::new(0., 1000.))),
        WebViewPoint::Device(DevicePoint::new(250., 250.)),
    );
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    let green = image::Rgba([0, 255, 0, 255]);
    let image = webview
        .rendering_context()
        .read_to_image(DeviceIntRect::from_size(DeviceIntSize::new(500, 500)))
        .unwrap();
    assert_eq!(
        *image.get_pixel(250, 250),
        green,
        "The page must be scrolled before recording"
    );
    delegate.recording.set(true);

    // An offscreen frame changes the scene but must never flash the viewport's old offset.
    for _ in 0..4 {
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "document.body.append(document.createElement('iframe'))",
        )
        .unwrap();
        wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "document.querySelector('iframe').remove()",
        )
        .unwrap();
        wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    }

    let pixels = delegate.pixels.borrow();
    assert!(!pixels.is_empty(), "The frame changes must have painted");
    assert!(
        pixels.iter().all(|pixel| *pixel == green),
        "Every intermediate frame must retain the scroll position: {pixels:?}"
    );
}

/// A [`RenderingContext`] that provides no surfman connection, which the trait
/// permits: `connection()` returns `None`. Every other method must forward to the
/// inner context; a defaulted `prepare_for_rendering` would bind no framebuffer.
struct ConnectionlessRenderingContext(Rc<dyn RenderingContext>);

impl RenderingContext for ConnectionlessRenderingContext {
    fn prepare_for_rendering(&self) {
        self.0.prepare_for_rendering();
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        self.0.read_to_image(source_rectangle)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.0.size()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        self.0.resize(size);
    }

    fn present(&self) {
        self.0.present();
    }

    fn make_current(&self) -> Result<(), Error> {
        self.0.make_current()
    }

    fn gleam_gl_api(&self) -> Rc<dyn gleam::gl::Gl> {
        self.0.gleam_gl_api()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.0.glow_gl_api()
    }

    fn create_texture(
        &self,
        surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        self.0.create_texture(surface)
    }

    fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
        self.0.destroy_texture(surface_texture)
    }

    fn refresh_driver(&self) -> Option<Rc<dyn RefreshDriver>> {
        self.0.refresh_driver()
    }
}

#[test]
fn test_create_webview_without_surfman_connection() {
    let servo_test = ServoTest::new();
    let rendering_context = Rc::new(ConnectionlessRenderingContext(
        servo_test.rendering_context.clone(),
    ));
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), rendering_context)
        .delegate(delegate.clone())
        .build();

    servo_test.spin(move || !delegate.url_changed.get());

    let url = webview.url();
    assert!(url.is_some());
    assert_eq!(url.unwrap().to_string(), "about:blank");
}

#[test]
fn test_create_webview_http() {
    let servo_test = ServoTest::new();

    static MESSAGE: &'static [u8] = b"<!DOCTYPE html>\nHello";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let delegate = Rc::new(WebViewDelegateImpl::default());

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url.as_url().clone())
        .build();

    servo_test.spin(move || !delegate.url_changed.get());

    let _ = server.close();

    let url = webview.url();
    assert!(url.is_some());
    let url = url.unwrap();
    assert_eq!(url.scheme(), "http");
    let host = url.host_str();
    assert!(host.is_some());
    assert_eq!(host.unwrap(), "localhost");
}

#[test]
fn test_create_webview_http_custom_host() {
    let servo_test = ServoTest::new();

    static MESSAGE: &'static [u8] = b"<!DOCTYPE html>\n<title>Hello</title>";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);
    let port = url.port().unwrap();

    let ip = "127.0.0.1".parse().unwrap();
    let mut host_table = HashMap::new();
    host_table.insert("www.example.com".to_owned(), ip);

    replace_host_table(host_table);

    let custom_url = ServoUrl::parse(&format!("http://www.example.com:{}", port)).unwrap();

    let delegate = Rc::new(WebViewDelegateImpl::default());

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(custom_url.clone().into_url())
        .build();

    servo_test.spin(move || !delegate.load_status_changed.get() || !delegate.url_changed.get());

    let _ = server.close();

    let page_title = webview.page_title();
    assert!(page_title.is_some());
    assert_eq!(page_title.unwrap(), "Hello");

    let url = webview.url();
    assert!(url.is_some());
    assert_eq!(url.unwrap(), custom_url.into_url());
}

#[test]
fn test_create_webview_and_immediately_drop_webview_before_shutdown() {
    let servo_test = ServoTest::new();
    WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone()).build();
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "the scene is only observable through a memory report, which aborts \
              the process on Windows (#37238)"
)]
fn test_closing_a_webview_removes_its_pipelines_from_the_scene() {
    let servo_test = ServoTest::new();
    let page_url = Url::parse(
        "data:text/html,<!DOCTYPE html>\
            <style>div{width:100px;height:20px;background:red;margin:2px}</style>\
            <div></div><div></div><div></div><div></div><div></div>",
    )
    .unwrap();

    // Both `WebView`s share the rendering context:
    // `Paint::remove_webview` drops the painter after last `WebView` is gone,
    // so a closed `WebView`'s state is only observable while another is alive.
    let kept_delegate = Rc::new(WebViewDelegateImpl::default());
    let kept = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(kept_delegate.clone())
        .url(page_url.clone())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &kept, &kept_delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &kept);

    let baseline = retained_display_list_bytes(&servo_test);

    let closed_delegate = Rc::new(WebViewDelegateImpl::default());
    let closed = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(closed_delegate.clone())
        .url(page_url)
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &closed, &closed_delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &closed);

    let with_both = retained_display_list_bytes(&servo_test);
    assert!(
        with_both > baseline,
        "A second loaded WebView should add retained display lists \
         ({baseline} bytes to {with_both} bytes)"
    );

    drop(closed);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &kept);

    // Compare against the baseline rather than `with_both`: the root display
    // list is rebuilt on removal, so a plain decrease would pass even if the
    // closed WebView's pipelines were never removed.
    let after = retained_display_list_bytes(&servo_test);
    assert!(
        after.abs_diff(baseline) < with_both.abs_diff(baseline) / 2,
        "Closing a WebView should return the scene to its single-WebView size \
         (baseline {baseline}, with both {with_both}, after closing {after} bytes)"
    );
}

#[test]
fn test_theme_change() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,page one").unwrap())
        .build();

    let is_dark_theme_script = "window.matchMedia('(prefers-color-scheme: dark)').matches";

    // The default theme is "light".
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(false)));

    // Changing the theme updates the current page.
    webview.notify_theme_change(Theme::Dark);
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(true)));

    delegate.reset();
    webview.load(Url::parse("data:text/html,page two").unwrap());
    servo_test.spin(move || !delegate.url_changed.get());

    // The theme persists after a navigation.
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(true)));

    // Now test the same thing, but setting the theme immediately after creating the WebView.
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,page one").unwrap())
        .build();
    webview.notify_theme_change(Theme::Dark);
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(true)));
}

#[test]
fn test_dark_theme_keeps_unstyled_page_colors_light() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <meta name=color-scheme content=dark><body>text</body>",
            )
            .unwrap(),
        )
        .build();
    webview.notify_theme_change(Theme::Dark);
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    let text_color = "getComputedStyle(document.body).color";
    let light_text = Ok(JSValue::String("rgb(0, 0, 0)".into()));

    // A page that opts into a dark color scheme gets dark default colors.
    let dark_text = evaluate_javascript(&servo_test, webview.clone(), text_color);
    assert_ne!(dark_text, light_text);

    // Opting out again restores light default colors, although the theme stays dark.
    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.querySelector('meta').content = 'light'; \
         getComputedStyle(document.body).color",
    );
    assert_eq!(result, light_text);

    // A page without color-scheme metadata keeps light default colors under a dark theme.
    delegate.reset();
    webview.load(Url::parse("data:text/html,<!DOCTYPE html><body>text</body>").unwrap());
    servo_test.spin(move || !delegate.url_changed.get());
    let is_dark_theme_script = "window.matchMedia('(prefers-color-scheme: dark)').matches";
    let result = evaluate_javascript(&servo_test, webview.clone(), is_dark_theme_script);
    assert_eq!(result, Ok(JSValue::Boolean(true)));
    let result = evaluate_javascript(&servo_test, webview.clone(), text_color);
    assert_eq!(result, light_text);
}

#[test]
fn test_theme_change_media_query_event() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                r#"data:text/html,<!DOCTYPE html><html><script>
            let mediaQueryChanges = 0;
            const mediaQueryList = window.matchMedia('(prefers-color-scheme: dark)');
            mediaQueryList.addEventListener('change', () => {
                mediaQueryChanges += 1;
                console.log(mediaQueryChanges);
            });
            </script></html>"#,
            )
            .unwrap(),
        )
        .build();

    // Check that we increment mediaQueryChanges each time the theme changes.

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let result = evaluate_javascript(&servo_test, webview.clone(), "mediaQueryChanges");
    assert_eq!(result, Ok(JSValue::Number(0.0)));

    webview.notify_theme_change(Theme::Dark);

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let result = evaluate_javascript(&servo_test, webview.clone(), "mediaQueryChanges");
    assert_eq!(result, Ok(JSValue::Number(1.0)));

    webview.notify_theme_change(Theme::Light);

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let result = evaluate_javascript(&servo_test, webview.clone(), "mediaQueryChanges");
    assert_eq!(result, Ok(JSValue::Number(2.0)));
}

#[test]
fn test_cursor_change() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><style> html { cursor: crosshair; margin: 0}</style><body>hello</body>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(10., 10.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Crosshair);

    delegate.reset();
    webview.notify_input_event(InputEvent::MouseLeftViewport(
        MouseLeftViewportEvent::default(),
    ));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Default);
}

// A test to ensure that the cursor doesn't change when hovering over a input with type color
#[test]
fn test_cursor_unchanged_input_color() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><body><input type=\"color\"><p>Test text for Cursor change</p></body>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(20., 65.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Text);

    delegate.reset();
    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(20., 25.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Default);
}

/// A test that ensure that negative resize requests do not get passed to the embedder.
#[test]
fn test_negative_resize_to_request() {
    let servo_test = ServoTest::new();
    struct WebViewResizeTestDelegate {
        rendering_context: Rc<dyn RenderingContext>,
        popup: RefCell<Option<WebView>>,
        resize_request: Cell<Option<DeviceIntSize>>,
    }

    impl WebViewDelegate for WebViewResizeTestDelegate {
        fn request_create_new(&self, parent_webview: WebView, request: CreateNewWebViewRequest) {
            let webview = request
                .builder(self.rendering_context.clone())
                .delegate(parent_webview.delegate())
                .build();
            self.popup.borrow_mut().replace(webview.clone());
        }

        fn request_resize_to(&self, _: WebView, requested_outer_size: DeviceIntSize) {
            self.resize_request.set(Some(requested_outer_size));
        }
    }

    let delegate = Rc::new(WebViewResizeTestDelegate {
        rendering_context: servo_test.rendering_context.clone(),
        popup: None.into(),
        resize_request: None.into(),
    });

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><script>\
                    let popup = window.open('about:blank');\
                    popup.resizeTo(-100, -100);\
                </script></body>",
            )
            .unwrap(),
        )
        .build();

    let load_webview = webview.clone();
    let _ = servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    let popup = delegate
        .popup
        .borrow()
        .clone()
        .expect("Should have created popup");

    let load_webview = popup.clone();
    let _ = servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    // Resize requests should be floored to 1.
    assert_eq!(
        delegate.resize_request.get(),
        Some(DeviceIntSize::new(1, 1))
    );

    // Ensure that the popup WebView is released before the end of the test.
    *delegate.popup.borrow_mut() = None;
}

/// This test verifies that trying to set the WebView size to a negative value does
/// not crash Servo.
#[test]
fn test_resize_webview_zero() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<!DOCTYPE html><body>hello</body>").unwrap())
        .build();
    webview.resize(PhysicalSize::new(0, 0));

    let load_webview = webview.clone();
    let _ = servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    // Reset the WebView size for other tests.
    webview.resize(PhysicalSize::new(500, 500));
}

/// This test ensure's that when a `WebView` is resize, input event are handled properly in the newly
/// exposed region.
#[test]
fn test_webview_resize_interactivity() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <style>\
                    html { margin: 0; }\
                    div { margin-top: 500px; width: 100px; height: 100px; cursor: crosshair; }\
                </style>\
                <body><div></div></body>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // Resize the WebView to expose the `<div>`.
    assert_eq!(webview.size(), Size2D::new(500., 500.));
    webview.resize(PhysicalSize::new(600, 600));

    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(
        DevicePoint::new(20., 520.).into(),
    )));

    let captured_delegate = delegate.clone();
    servo_test.spin(move || !captured_delegate.cursor_changed.get());
    assert_eq!(webview.cursor(), Cursor::Crosshair);
}

#[test]
fn test_page_zoom() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    // Default zoom should be 1.0
    assert_eq!(webview.page_zoom(), 1.0);

    webview.set_page_zoom(1.5);
    assert_eq!(webview.page_zoom(), 1.5);

    webview.set_page_zoom(0.5);
    assert_eq!(webview.page_zoom(), 0.5);

    // Should clamp to minimum
    webview.set_page_zoom(-1.0);
    assert_eq!(webview.page_zoom(), 0.1);

    // Should clamp to maximum
    webview.set_page_zoom(100.0);
    assert_eq!(webview.page_zoom(), 10.0);
}

#[test]
fn test_viewport_meta_tag_initial_scale() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.viewport_meta_enabled = true;
        preferences.dom_visual_viewport_enabled = true;
        builder.preferences(preferences)
    });

    let initial_scale: f64 = 2.0;

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                format!(
                    "data:text/html,\
                    <!DOCTYPE html>\
                    <meta name=viewport content=\"initial-scale={}\">",
                    initial_scale
                )
                .as_str(),
            )
            .unwrap(),
        )
        .build();

    // Initially HiDPI should be 1.0
    assert_eq!(webview.hidpi_scale_factor().get(), 1.0);

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // HiDPI should be same after parsing the viewport meta from page.
    assert_eq!(webview.hidpi_scale_factor().get(), 1.0);

    // devicePixelRatio should be unaffected by Meta Tag.
    assert_eq!(
        Ok(JSValue::Number(webview.hidpi_scale_factor().get() as f64)),
        evaluate_javascript(&servo_test, webview.clone(), "window.devicePixelRatio;")
    );

    // Meta Tag should affect VisualViewport Scale.
    assert_eq!(
        Ok(JSValue::Number(initial_scale)),
        evaluate_javascript(&servo_test, webview.clone(), "window.visualViewport.scale;")
    );
}

#[test]
fn test_show_and_hide_ime() {
    let servo_test = ServoTest::new();

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                <input type=\"text\" value=\"servo\" style=\"width: 200px; height: 200px;\">",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    click_at_point(&webview, Point2D::new(150., 150.), MouseButton::Primary);

    // The form control should be shown.
    let captured_delegate = delegate.clone();
    servo_test.spin(move || captured_delegate.number_of_controls_shown.get() != 1);

    {
        let controls = delegate.controls_shown.borrow();
        assert_eq!(controls.len(), 1);
        let EmbedderControl::InputMethod(ime) = &controls[0] else {
            unreachable!("Expected embedder control to be an IME");
        };

        assert_eq!(ime.input_method_type(), InputMethodType::Text);
        assert_eq!(ime.text(), "servo");
        assert_eq!(ime.insertion_point(), Some(5));
    }

    click_at_point(&webview, Point2D::new(300., 300.), MouseButton::Primary);

    // The form control should be hidden when the field no longer has focus.
    let captured_delegate = delegate.clone();
    servo_test.spin(move || captured_delegate.number_of_controls_hidden.get() != 1);
}

/// Text an input method commits without a composition is inserted at the
/// caret (upstream's `test_commit_without_composition`, ported to this file's
/// helpers).
#[test]
fn test_commit_without_composition() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                <input id=\"field\"> \
                <script> \
                    window.__seen = []; \
                    document.getElementById('field').addEventListener('input', event => \
                        __seen.push(event.inputType + ':' + event.data)); \
                </script>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.getElementById('field').focus()",
    )
    .expect("focus() should evaluate");

    webview.notify_input_event(InputEvent::Ime(ImeEvent::Commit("hello".to_owned())));
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Commit("世界".to_owned())));
    assert!(
        evaluate_until(
            &servo_test,
            &webview,
            "document.getElementById('field').value === 'hello世界' && \
                window.__seen.join() === 'insertText:hello,insertText:世界'",
            std::time::Duration::from_secs(5)
        ),
        "committed text was not inserted, or its input events were wrong"
    );
}

/// Caret metadata comes from the actual control/selection, never an embedder's empty buffer.
#[test]
fn test_input_method_caret_metadata() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.network_http_proxy_uri = String::new();
        preferences.network_https_proxy_uri = String::new();
        preferences.dom_exec_command_enabled = true;
        builder.preferences(preferences)
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html;charset=utf-8,<!doctype html><input id='field' value='a🦊b'><textarea id='area'>a🦊b</textarea><div id='editor' contenteditable><span>a🦊</span><b>b</b></div><div id='host'></div>").unwrap())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let timeout = std::time::Duration::from_secs(5);
    let check = |script: &str, expected: Option<u32>| {
        delegate.input_method_carets.borrow_mut().clear();
        evaluate_javascript(&servo_test, webview.clone(), script).expect("script should evaluate");
        assert!(
            spin_until(&servo_test, timeout, || {
                delegate
                    .input_method_carets
                    .borrow()
                    .last()
                    .is_some_and(|(_, caret)| *caret == expected)
            }),
            "no expected caret {expected:?} for {script}"
        );
        let control = delegate.input_method_carets.borrow().last().unwrap().0;
        assert!(
            delegate.controls_shown.borrow().iter().any(|shown| {
                matches!(shown, EmbedderControl::InputMethod(ime) if ime.id() == control)
            }),
            "caret was not tagged with an actual input method control"
        );
    };
    check("field.focus(); field.setSelectionRange(3, 3)", Some(3));
    check("field.setSelectionRange(0, 3)", None);
    check("area.focus(); area.setSelectionRange(4, 4)", Some(4));
    check(
        "editor.focus(); getSelection().collapse(editor.firstChild.firstChild, 3)",
        Some(3),
    );
    check(
        "getSelection().collapse(editor.lastChild.firstChild, 1)",
        Some(4),
    );
    check("getSelection().collapse(editor, 1)", Some(3));
    check("getSelection().selectAllChildren(editor)", None);
    check(
        "editor.innerHTML='<p>a</p><p><br></p><p>b</p>'; getSelection().collapse(editor.lastChild.firstChild, 1)",
        Some(2),
    );
    check(
        "editor.textContent=''; getSelection().collapse(editor, 0)",
        Some(0),
    );
    delegate.input_method_carets.borrow_mut().clear();
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Commit("é🦊".into())));
    assert!(evaluate_until(&servo_test, &webview, "editor.textContent === 'é🦊'", timeout), "commit state: {:?}", evaluate_javascript(&servo_test, webview.clone(), "document.activeElement.id + '|' + editor.innerHTML + '|' + field.value + '|' + area.value"));
    assert!(spin_until(&servo_test, timeout, || {
        delegate.input_method_carets.borrow().last().is_some_and(|(_, caret)| *caret == Some(3))
    }), "commit caret reports: {:?}", delegate.input_method_carets.borrow());
    check(
        "editor.textContent='a'.repeat(65537); getSelection().collapse(editor.firstChild, 65537)",
        None,
    );
    check(
        "editor.innerHTML='<i></i>'.repeat(10001)+'z'; getSelection().collapse(editor.lastChild, 1)",
        None,
    );
    check(
        "var root=host.attachShadow({mode:'closed'}); window.innerEditor=document.createElement('div'); innerEditor.contentEditable='true'; innerEditor.textContent='é🦊'; root.append(innerEditor); innerEditor.focus(); getSelection().collapse(innerEditor.firstChild, 3)",
        Some(3),
    );
    let top_level_control = delegate.input_method_carets.borrow().last().unwrap().0;
    check(
        "var frame=document.createElement('iframe'); frame.onload=function(){var input=frame.contentDocument.getElementById('inner'); input.focus(); input.setSelectionRange(2,2)}; frame.srcdoc=\"<input id='inner' value='abc'>\"; document.body.append(frame)",
        Some(2),
    );
    assert_ne!(
        delegate.input_method_carets.borrow().last().unwrap().0.pipeline_id,
        top_level_control.pipeline_id,
    );
}

/// A focused editing host asks for a multiline text input method, as a `<textarea>` does, and
/// gives it up on blur, when it stops being editable and when it is removed.
#[test]
fn test_ime_for_editing_host() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                <div id=\"editor\" contenteditable style=\"width: 200px; height: 200px\"> \
                servo</div> \
                <div id=\"other\" tabindex=\"0\">other</div> \
                <script>window.__editor = document.getElementById('editor');</script>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let timeout = std::time::Duration::from_secs(5);
    let run = |script: &str| {
        evaluate_javascript(&servo_test, webview.clone(), script).expect("script should evaluate");
    };

    click_at_point(&webview, Point2D::new(100., 100.), MouseButton::Primary);
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, timeout, move || {
            captured_delegate.number_of_controls_shown.get() == 1
        }),
        "a clicked editing host asked for no input method"
    );
    {
        let controls = delegate.controls_shown.borrow();
        let EmbedderControl::InputMethod(ime) = &controls[0] else {
            unreachable!("Expected embedder control to be an IME");
        };
        assert_eq!(ime.input_method_type(), InputMethodType::Text);
        assert!(ime.multiline());
    }

    // Blur, and focus on an element that is not editable, which asks for nothing.
    run("document.getElementById('other').focus()");
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, timeout, move || {
            captured_delegate.number_of_controls_hidden.get() == 1
        }),
        "the input method stayed after the editing host lost focus"
    );

    // An editing host that stops being editable while focused gets no blur event.
    run("__editor.focus()");
    let captured_delegate = delegate.clone();
    assert!(spin_until(&servo_test, timeout, move || {
        captured_delegate.number_of_controls_shown.get() == 2
    }));
    run("__editor.removeAttribute('contenteditable')");
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, timeout, move || {
            captured_delegate.number_of_controls_hidden.get() == 2
        }),
        "the input method stayed after the editing host stopped being editable"
    );

    // Nor does an editing host removed from the document while focused.
    run("__editor.setAttribute('contenteditable', ''); __editor.focus()");
    let captured_delegate = delegate.clone();
    assert!(spin_until(&servo_test, timeout, move || {
        captured_delegate.number_of_controls_shown.get() == 3
    }));
    run("__editor.remove()");
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, timeout, move || {
            captured_delegate.number_of_controls_hidden.get() == 3
        }),
        "the input method stayed after the focused editing host was removed"
    );

    // A focus event dispatched by script asks for nothing.
    run("document.body.append(__editor); \
        __editor.dispatchEvent(new FocusEvent('focus'))");
    let captured_delegate = delegate.clone();
    assert!(
        !spin_until(
            &servo_test,
            std::time::Duration::from_millis(500),
            move || captured_delegate.number_of_controls_shown.get() != 3
        ),
        "an untrusted focus event asked for an input method"
    );

    // Nor does an editing host whose focus listener moves focus on: no blur would hide it.
    run("__editor.addEventListener('focus', \
            () => document.getElementById('other').focus(), {once: true}); \
        __editor.focus()");
    let captured_delegate = delegate.clone();
    assert!(
        !spin_until(
            &servo_test,
            std::time::Duration::from_millis(500),
            move || captured_delegate.number_of_controls_shown.get() != 3
        ),
        "an editing host that lost focus to its focus listener asked for an input method"
    );
}

/// Typing into an editing host fires the input events of user input, carrying the inserted
/// text, and edits the focused editing host only.
#[test]
fn test_typing_in_editing_host() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.network_http_proxy_uri = String::new();
        preferences.network_https_proxy_uri = String::new();
        preferences.dom_exec_command_enabled = true;
        builder.preferences(preferences)
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                <div id=\"editor\" contenteditable>ab</div> \
                <div id=\"other\" tabindex=\"0\">other</div> \
                <script> \
                    window.__editor = document.getElementById('editor'); \
                    window.__seen = []; \
                    for (const type of ['beforeinput', 'input']) { \
                        document.addEventListener(type, event => __seen.push([type, \
                            event.inputType, event.data, event.isTrusted, event.composed, \
                            event.cancelable].join())); \
                    } \
                    document.addEventListener('beforeinput', event => { \
                        if (event.data === 'x') event.preventDefault(); \
                    }); \
                </script>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let timeout = std::time::Duration::from_secs(5);
    let run = |script: &str| {
        evaluate_javascript(&servo_test, webview.clone(), script).expect("script should evaluate");
    };
    let press = |key: Key| {
        for state in [KeyState::Down, KeyState::Up] {
            webview.notify_input_event(InputEvent::Keyboard(
                servo::KeyboardEvent::from_state_and_key(state, key.clone()),
            ));
        }
    };

    run("__editor.focus(); getSelection().collapse(__editor.firstChild, 2)");
    press(Key::Character("c".into()));
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Commit("dé".to_owned())));
    press(Key::Named(NamedKey::Backspace));
    assert!(
        evaluate_until(
            &servo_test,
            &webview,
            "__editor.textContent === 'abcd'",
            timeout
        ),
        "typing, committing and deleting did not edit the editing host"
    );
    assert_eq!(
        evaluate_javascript(&servo_test, webview.clone(), "__seen.join(' ')"),
        Ok(JSValue::String(
            "beforeinput,insertText,c,true,true,true input,insertText,c,true,true,false \
            beforeinput,insertText,dé,true,true,true input,insertText,dé,true,true,false \
            beforeinput,deleteContentBackward,,true,true,true \
            input,deleteContentBackward,,true,true,false"
                .into()
        ))
    );

    // The arrow keys move the caret.
    press(Key::Named(NamedKey::ArrowLeft));
    press(Key::Character("X".into()));
    assert!(
        evaluate_until(
            &servo_test,
            &webview,
            "__editor.textContent === 'abcXd'",
            timeout
        ),
        "the left arrow key did not move the caret"
    );

    // A canceled beforeinput event inserts nothing.
    press(Key::Character("x".into()));
    assert_eq!(
        evaluate_javascript(&servo_test, webview.clone(), "__editor.textContent"),
        Ok(JSValue::String("abcXd".into()))
    );

    // Keystrokes meant for another focused element leave a selection in the editing host alone.
    run("document.getElementById('other').focus(); \
        getSelection().collapse(__editor.firstChild, 1)");
    press(Key::Character("z".into()));
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Commit("y".to_owned())));
    press(Key::Named(NamedKey::Backspace));
    assert_eq!(
        evaluate_javascript(&servo_test, webview.clone(), "__editor.textContent"),
        Ok(JSValue::String("abcXd".into())),
        "input went to an editing host that does not have focus"
    );
}

/// IME updates are visible immediately and replace their own range, not the next field.
#[test]
fn test_composition_in_editing_host() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.network_http_proxy_uri = String::new();
        preferences.network_https_proxy_uri = String::new();
        preferences.dom_exec_command_enabled = true;
        builder.preferences(preferences)
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><div id='editor' contenteditable>ab</div>\
             <input id='other'><script>\
             window.__editor = document.getElementById('editor');\
             window.__other = document.getElementById('other'); window.__seen = [];\
             for (const type of ['compositionstart', 'compositionupdate', 'compositionend',\
                                 'beforeinput', 'input']) {\
                 document.addEventListener(type, event => {\
                     __seen.push([type, event.data, event.inputType || '',\
                         event.isComposing || false, event.isTrusted,\
                         event.composed, event.cancelable].join('|'));\
                     if (type === 'beforeinput') event.preventDefault();\
                 });\
             }</script>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let timeout = std::time::Duration::from_secs(5);
    let run = |script: &str| {
        evaluate_javascript(&servo_test, webview.clone(), script).expect("script should evaluate");
    };
    let compose = |state, data: &str| {
        webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
            state,
            data: data.into(),
        })));
    };
    let has_text = |text: &str| {
        evaluate_until(
            &servo_test,
            &webview,
            &format!("__editor.textContent === '{text}'"),
            timeout,
        )
    };
    run("__editor.focus(); getSelection().collapse(__editor.firstChild, 1)");
    compose(CompositionState::Start, "");
    compose(CompositionState::Update, "n");
    assert!(
        has_text("anb"),
        "the first composition update was invisible"
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "getSelection().isCollapsed && getSelection().focusOffset === 2"
        ),
        Ok(JSValue::Boolean(true))
    );
    assert_eq!(
        evaluate_javascript(&servo_test, webview.clone(), "__seen.join(' ')"),
        Ok(JSValue::String(
            "compositionstart|||false|true|true|true \
             compositionupdate|n||false|true|true|false \
             beforeinput|n|insertCompositionText|true|true|true|false \
             input|n|insertCompositionText|true|true|true|false"
                .into()
        ))
    );
    compose(CompositionState::Update, "ni");
    assert!(has_text("anib"), "an update appended instead of replacing");
    compose(CompositionState::Update, "");
    assert!(has_text("ab"), "an empty update did not remove the preview");
    compose(CompositionState::Update, "é🦊");
    assert!(has_text("aé🦊b"), "UTF-16 preview offsets were lost");
    compose(CompositionState::End, "été");
    assert!(
        has_text("aétéb"),
        "final text did not replace the preview once"
    );
    run("window.__seen = []");
    compose(CompositionState::Start, "");
    compose(CompositionState::Update, "x");
    assert!(has_text("aétéxb"));
    run("__other.focus()");
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "__seen.some(row => row.startsWith('compositionend|x|'))"
        ),
        Ok(JSValue::Boolean(true)),
        "blur did not end the page's composition session"
    );
    compose(CompositionState::Update, "late");
    compose(CompositionState::End, "late");
    compose(CompositionState::Start, "");
    assert!(evaluate_until(
        &servo_test,
        &webview,
        "__seen.filter(row => row.startsWith('compositionstart|')).length === 2",
        timeout
    ));
    assert_eq!(
        evaluate_javascript(&servo_test, webview.clone(), "__other.value"),
        Ok(JSValue::String(String::new())),
        "late composition reached the next field"
    );
    assert!(
        has_text("aétéxb"),
        "late composition changed the blurred editor"
    );

    // Returning to the same field and caret is not the same native editing session.
    run("__editor.focus(); getSelection().collapse(__editor.firstChild, 5)");
    compose(CompositionState::Start, "");
    compose(CompositionState::Update, "q");
    assert!(has_text("aétéxqb"));
    run(
        "__other.focus(); __editor.focus(); getSelection().collapse(__editor.firstChild, 6); \
         window.__barrier = false; __editor.addEventListener('compositionstart', () => __barrier = true, {once:true})",
    );
    compose(CompositionState::Update, "late");
    compose(CompositionState::End, "late");
    compose(CompositionState::Start, "");
    assert!(evaluate_until(&servo_test, &webview, "__barrier", timeout));
    assert!(
        has_text("aétéxqb"),
        "a blur/refocus cycle revived the old composition"
    );
}

/// A page can make a live field read-only before an already queued IME update arrives.
#[test]
fn test_composition_stops_when_a_text_control_becomes_readonly() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<input value='ab'><textarea>ab</textarea>").unwrap())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let timeout = std::time::Duration::from_secs(5);
    let compose = |state, data: &str| {
        webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
            state,
            data: data.into(),
        })));
    };
    for selector in ["input", "textarea"] {
        evaluate_javascript(&servo_test, webview.clone(), &format!(
            "window.__field = document.querySelector('{selector}'); __field.focus(); __field.setSelectionRange(2, 2); \
             window.__starts = 0; __field.addEventListener('compositionstart', () => ++__starts); \
             window.__ended = null; __field.addEventListener('compositionend', event => __ended = event.data)"
        )).unwrap();
        compose(CompositionState::Start, "");
        compose(CompositionState::Update, "x");
        assert!(evaluate_until(
            &servo_test,
            &webview,
            "__field.value === 'abx'",
            timeout
        ));
        evaluate_javascript(&servo_test, webview.clone(), "__field.blur()").unwrap();
        assert_eq!(
            evaluate_javascript(
                &servo_test,
                webview.clone(),
                "[__ended, __field.value, __field.selectionStart, __field.selectionEnd].join('|')"
            ),
            Ok(JSValue::String("x|abx|3|3".into())),
            "blur did not finish the {selector} preview without reinserting it"
        );
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "__field.value = 'ab'; __field.focus(); __field.setSelectionRange(2, 2); __starts = 0",
        )
        .unwrap();
        compose(CompositionState::Start, "");
        compose(CompositionState::Update, "x");
        assert!(evaluate_until(
            &servo_test,
            &webview,
            "__field.value === 'abx'",
            timeout
        ));
        evaluate_javascript(&servo_test, webview.clone(), "__field.readOnly = true").unwrap();
        compose(CompositionState::Update, "y");
        compose(CompositionState::End, "z");
        compose(CompositionState::Start, "");
        assert!(evaluate_until(
            &servo_test,
            &webview,
            "__starts === 2",
            timeout
        ));
        assert!(
            evaluate_until(&servo_test, &webview, "__field.value === 'abx'", timeout),
            "composition changed a read-only {selector}"
        );
    }
}

/// Input listeners must not redirect a preview or make the next update delete other text.
#[test]
fn test_composition_cannot_follow_selection_moved_by_input_events() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.dom_exec_command_enabled = true;
        builder.preferences(preferences)
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<div id='editor' contenteditable>abc</div>").unwrap())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let timeout = std::time::Duration::from_secs(5);
    for (event_type, expected) in [("input", "nbc"), ("beforeinput", "abc")] {
        evaluate_javascript(&servo_test, webview.clone(), &format!(
            "document.body.textContent = ''; window.__editor = document.createElement('div'); \
             __editor.contentEditable = 'true'; __editor.textContent = 'abc'; document.body.append(__editor); \
             window.__starts = 0; __editor.addEventListener('compositionstart', () => ++__starts); \
             __editor.focus(); getSelection().setBaseAndExtent(__editor.firstChild, 0, __editor.firstChild, 1); \
             __editor.addEventListener('{event_type}', () => getSelection().collapse(__editor.firstChild, 3), {{once:true}})"
        )).unwrap();
        for (state, data) in [
            (CompositionState::Start, ""),
            (CompositionState::Update, "n"),
            (CompositionState::Update, "ni"),
            (CompositionState::End, "ni"),
            (CompositionState::Start, ""),
        ] {
            webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
                state,
                data: data.into(),
            })));
        }
        // A new native start is a barrier even if every prior update was deliberately ignored.
        assert!(evaluate_until(
            &servo_test,
            &webview,
            "__starts === 2",
            timeout
        ));
        assert_eq!(
            evaluate_javascript(&servo_test, webview.clone(), "__editor.textContent"),
            Ok(JSValue::String(expected.into())),
            "{event_type} redirected native composition"
        );
    }
}

/// Multiline Android input methods may commit LF instead of sending an Enter key.
#[test]
fn test_committed_newline_is_a_cancelable_paragraph_edit() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.dom_exec_command_enabled = true;
        builder.preferences(preferences)
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse(
            "data:text/html,<div id='editor' contenteditable>a</div><script>\
             window.__events=[]; window.__cancel=false;\
             for(const type of ['beforeinput','input']) editor.addEventListener(type,e=>{\
               __events.push([type,e.inputType,String(e.data)].join('|'));\
               if(__cancel && type==='beforeinput' && e.inputType==='insertParagraph') e.preventDefault();\
             });</script>"
        ).unwrap())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let run = |script: &str| evaluate_javascript(&servo_test, webview.clone(), script).unwrap();
    run("editor.focus(); getSelection().collapse(editor.firstChild,1)");
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Commit("\n".into())));
    let timeout = std::time::Duration::from_secs(5);
    assert!(evaluate_until(
        &servo_test,
        &webview,
        "__events.length === 2",
        timeout
    ));
    assert_eq!(
        run("__events.join(' ')"),
        JSValue::String("beforeinput|insertParagraph|null input|insertParagraph|null".into())
    );
    assert_eq!(
        run("editor.innerHTML"),
        JSValue::String("a<div><br></div>".into())
    );
    run(
        "editor.innerHTML='a'; getSelection().collapse(editor.firstChild,1); __events=[]; __cancel=true",
    );
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Commit("\n".into())));
    assert!(evaluate_until(
        &servo_test,
        &webview,
        "__events.length >= 1",
        timeout
    ));
    assert_eq!(
        run("__events.join(' ')"),
        JSValue::String("beforeinput|insertParagraph|null".into())
    );
    assert_eq!(run("editor.innerHTML"), JSValue::String("a".into()));
}

/// Spin the event loop until `condition` holds or `timeout` elapses, returning
/// whether `condition` was met. Unlike [`ServoTest::spin`] this cannot wait
/// forever, which is what a regression test needs when the behavior it checks
/// for may never happen.
fn spin_until(
    servo_test: &ServoTest,
    timeout: std::time::Duration,
    condition: impl Fn() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while !condition() && std::time::Instant::now() < deadline {
        servo_test.servo().spin_event_loop();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    condition()
}

/// Poll a JavaScript expression until it evaluates to `true` or `timeout`
/// elapses, returning whether that happened. Each evaluation turns the event
/// loop, so pending script work completes while polling.
fn evaluate_until(
    servo_test: &ServoTest,
    webview: &WebView,
    script: &str,
    timeout: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Ok(JSValue::Boolean(true)) = evaluate_javascript(servo_test, webview.clone(), script)
        {
            return true;
        }
    }
    false
}

/// Shadow-root focus/blur must request/release the IME without changing listener retargeting.
/// Typing keeps Servo's current composition behavior and untrusted-input guard.
#[test]
fn test_ime_in_shadow_dom() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                <div id=\"host\"></div> \
                <script> \
                    const root = document.getElementById('host').attachShadow({mode: 'open'}); \
                    root.innerHTML = '<input type=\"text\" id=\"field\" value=\"servo\">'; \
                    window.__field = root.getElementById('field'); \
                    window.__seen = []; \
                    for (const type of ['focus', 'blur']) { \
                        document.addEventListener(type, event => \
                            __seen.push(type + ':' + (event.target.id || event.target.nodeName)), \
                            true); \
                    } \
                    document.addEventListener('input', event => __seen.push( \
                        'input:' + (event.target.id || event.target.nodeName) + ':' + \
                        (event.inputType || '') + ':' + (event.data || ''))); \
                    root.addEventListener('compositionstart', event => { \
                        event.preventDefault(); \
                        __seen.push('compositionstart:' + event.target.id); \
                    }); \
                    root.addEventListener('compositionend', event => __seen.push( \
                        'compositionend:' + event.target.id + ':' + event.data)); \
                </script>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // Focusing the field must show the input method editor.
    evaluate_javascript(&servo_test, webview.clone(), "window.__field.focus()")
        .expect("focus() should evaluate");
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, std::time::Duration::from_secs(5), move || {
            captured_delegate.number_of_controls_shown.get() == 1
        }),
        "IME control was not shown for a focused <input> inside a shadow root"
    );
    {
        let controls = delegate.controls_shown.borrow();
        let EmbedderControl::InputMethod(ime) = &controls[0] else {
            unreachable!("Expected embedder control to be an IME");
        };
        assert_eq!(ime.input_method_type(), InputMethodType::Text);
        assert_eq!(ime.text(), "servo");
    }

    // Page listeners outside the shadow root observe the retargeted host.
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('focus:host')"
        ),
        Ok(JSValue::Boolean(true))
    );

    // Trusted composition events insert their text at the caret. A canceled
    // compositionstart must not disturb the compositionend insertion.
    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "window.__field.setSelectionRange(\
            window.__field.value.length, window.__field.value.length)",
    )
    .expect("setSelectionRange should evaluate");
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
        state: CompositionState::Start,
        data: "w".into(),
    })));
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
        state: CompositionState::End,
        data: "world".into(),
    })));
    assert!(
        evaluate_until(
            &servo_test,
            &webview,
            "window.__field.value === 'servoworld'",
            std::time::Duration::from_secs(5)
        ),
        "composition text was not inserted into the shadow <input>"
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('compositionstart:field') && \
                window.__seen.includes('compositionend:field:world')"
        ),
        Ok(JSValue::Boolean(true)),
        "composition events were not delivered inside the shadow root"
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('input:host:insertCompositionText:world')"
        ),
        Ok(JSValue::Boolean(true)),
        "composed input event was not observed retargeted to the host"
    );

    // An untrusted composition event must not insert text.
    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "window.__field.dispatchEvent(\
            new CompositionEvent('compositionend', {data: 'sneaky'}))",
    )
    .expect("dispatchEvent should evaluate");
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__field.value.includes('sneaky')"
        ),
        Ok(JSValue::Boolean(false))
    );

    // A canceled trusted keydown must not insert text either.
    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "root.addEventListener('keydown', event => event.preventDefault())",
    )
    .expect("addEventListener should evaluate");
    webview.notify_input_event(InputEvent::Keyboard(
        servo::KeyboardEvent::from_state_and_key(KeyState::Down, Key::Character("q".into())),
    ));
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__field.value === 'servoworld'"
        ),
        Ok(JSValue::Boolean(true)),
        "canceled keydown inserted text"
    );

    // Blurring the field hides the input method editor.
    evaluate_javascript(&servo_test, webview.clone(), "window.__field.blur()")
        .expect("blur() should evaluate");
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, std::time::Duration::from_secs(5), move || {
            captured_delegate.number_of_controls_hidden.get() == 1
        }),
        "IME control was not hidden when a shadow <input> lost focus"
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('blur:host')"
        ),
        Ok(JSValue::Boolean(true))
    );
}

/// Same coverage as [`test_ime_in_shadow_dom`], but with a `<textarea>` in a
/// closed shadow root nested inside an open one: events pass two shadow
/// boundaries and retarget to the outermost host.
#[test]
fn test_ime_in_nested_shadow_dom() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html> \
                <div id=\"host\"></div> \
                <script> \
                    const outer = document.getElementById('host').attachShadow({mode: 'open'}); \
                    outer.innerHTML = '<div id=\"mid\"></div>'; \
                    const inner = outer.getElementById('mid').attachShadow({mode: 'closed'}); \
                    const field = document.createElement('textarea'); \
                    field.value = 'abc'; \
                    inner.appendChild(field); \
                    window.__field = field; \
                    window.__seen = []; \
                    for (const type of ['focus', 'blur']) { \
                        document.addEventListener(type, event => \
                            __seen.push(type + ':' + (event.target.id || event.target.nodeName)), \
                            true); \
                    } \
                    document.addEventListener('input', event => __seen.push( \
                        'input:' + (event.target.id || event.target.nodeName) + ':' + \
                        (event.inputType || '') + ':' + (event.data || ''))); \
                    inner.addEventListener('compositionend', event => __seen.push( \
                        'compositionend:' + event.target.nodeName + ':' + event.data)); \
                </script>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    evaluate_javascript(&servo_test, webview.clone(), "window.__field.focus()")
        .expect("focus() should evaluate");
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, std::time::Duration::from_secs(5), move || {
            captured_delegate.number_of_controls_shown.get() == 1
        }),
        "IME control was not shown for a focused <textarea> inside nested shadow roots"
    );
    {
        let controls = delegate.controls_shown.borrow();
        let EmbedderControl::InputMethod(ime) = &controls[0] else {
            unreachable!("Expected embedder control to be an IME");
        };
        assert_eq!(ime.input_method_type(), InputMethodType::Text);
        assert_eq!(ime.text(), "abc");
    }
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('focus:host')"
        ),
        Ok(JSValue::Boolean(true)),
        "focus was not observed retargeted to the outermost host"
    );

    evaluate_javascript(
        &servo_test,
        webview.clone(),
        "window.__field.setSelectionRange(\
            window.__field.value.length, window.__field.value.length)",
    )
    .expect("setSelectionRange should evaluate");
    webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(CompositionEvent {
        state: CompositionState::End,
        data: "def".into(),
    })));
    assert!(
        evaluate_until(
            &servo_test,
            &webview,
            "window.__field.value === 'abcdef'",
            std::time::Duration::from_secs(5)
        ),
        "composition text was not inserted into the nested shadow <textarea>"
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('compositionend:TEXTAREA:def')"
        ),
        Ok(JSValue::Boolean(true)),
        "compositionend was not delivered inside the closed shadow root"
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('input:host:insertCompositionText:def')"
        ),
        Ok(JSValue::Boolean(true)),
        "composed input event was not observed retargeted to the outermost host"
    );

    evaluate_javascript(&servo_test, webview.clone(), "window.__field.blur()")
        .expect("blur() should evaluate");
    let captured_delegate = delegate.clone();
    assert!(
        spin_until(&servo_test, std::time::Duration::from_secs(5), move || {
            captured_delegate.number_of_controls_hidden.get() == 1
        }),
        "IME control was not hidden when a nested shadow <textarea> lost focus"
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.__seen.includes('blur:host')"
        ),
        Ok(JSValue::Boolean(true))
    );
}

#[test]
fn test_alert_dialog() {
    test_simple_dialog("window.alert('Alert');", |dialog| {
        let SimpleDialog::Alert(..) = dialog else {
            unreachable!("Expected dialog to be a SimpleDialog::Alert");
        };
        assert_eq!(dialog.message(), "Alert");
    });
}

#[test]
fn test_prompt_dialog() {
    test_simple_dialog("window.prompt('Prompt');", |dialog| {
        let SimpleDialog::Prompt(..) = dialog else {
            unreachable!("Expected dialog to be a SimpleDialog::Prompt");
        };
        assert_eq!(dialog.message(), "Prompt");
    });
}

#[test]
fn test_confirm_dialog() {
    test_simple_dialog("window.confirm('Confirm');", |dialog| {
        let SimpleDialog::Confirm(..) = dialog else {
            unreachable!("Expected dialog to be a SimpleDialog::Confirm");
        };
        assert_eq!(dialog.message(), "Confirm");
    });
}

// A helper function to share code among the dialog tests.
//
// `prompt` must be a string that can be used in the `onclick` attribute and therefore must
// be escaped correctly. Use single quotes instead of double quotes for string literals.
fn test_simple_dialog(prompt: &str, validate: impl Fn(&SimpleDialog)) {
    let make_test_html = |prompt: &str| {
        let html = format!(
            "data:text/html,<!DOCTYPE html>\
            <input type=\"button\" value=\"click\" style=\"width: 200px; height: 200px;\"\
            onclick=\"{}\">",
            prompt
        );
        Url::parse(&html).unwrap()
    };

    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(make_test_html(prompt))
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // The dialog should NOT be shown.
    assert!(delegate.active_dialog.borrow().is_none());

    click_at_point(&webview, Point2D::new(100., 100.), MouseButton::Primary);
    let captured_delegate = delegate.clone();
    servo_test.spin(move || captured_delegate.active_dialog.borrow().is_none());

    let active_dialog = delegate.active_dialog.borrow();
    validate(
        active_dialog
            .as_ref()
            .expect("the spin call above ensures this is not None"),
    );
}

#[test]
fn test_can_go_forward_and_can_go_back() {
    let servo_test = ServoTest::new();

    let page_1_url = Url::parse("data:text/html,<!DOCTYPE html> page 1").unwrap();
    let page_2_url = Url::parse("data:text/html,<!DOCTYPE html> page 2").unwrap();

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(page_1_url.clone())
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    assert!(!webview.can_go_forward());
    assert!(!webview.can_go_back());

    let load_webview = webview.clone();
    webview.load(page_2_url.clone());
    servo_test.spin(move || load_webview.url() != Some(page_2_url.clone()));

    assert!(!webview.can_go_forward());
    assert!(webview.can_go_back());

    webview.go_back(1);

    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.url() != Some(page_1_url.clone()));

    assert!(webview.can_go_forward());
    assert!(!webview.can_go_back());
}

#[test]
fn test_pinch_zoom_update_dom_visual_viewport() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.dom_visual_viewport_enabled = true;
        builder.preferences(preferences)
    });

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<!DOCTYPE html><body>Hello world!</body>").unwrap())
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    let eval_visual_viewport = |attribute: &str| match evaluate_javascript(
        &servo_test,
        webview.clone(),
        format!("window.visualViewport.{}", attribute),
    ) {
        Ok(JSValue::Number(number)) => Some(number),
        _ => None,
    };

    // Default value of the DOM visual viewport is initialized correctly.
    assert_eq!(eval_visual_viewport("scale"), Some(1.));
    assert_eq!(eval_visual_viewport("width"), Some(500.));
    assert_eq!(eval_visual_viewport("height"), Some(500.));
    assert_eq!(eval_visual_viewport("offsetLeft"), Some(0.));
    assert_eq!(eval_visual_viewport("offsetTop"), Some(0.));

    webview.adjust_pinch_zoom(5., DevicePoint::new(100., 100.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // The visual viewport size and offset is correct after a pinch zoom.
    assert_eq!(eval_visual_viewport("scale"), Some(5.));
    assert_eq!(eval_visual_viewport("width"), Some(100.));
    assert_eq!(eval_visual_viewport("height"), Some(100.));
    assert_eq!(eval_visual_viewport("offsetLeft"), Some(80.));
    assert_eq!(eval_visual_viewport("offsetTop"), Some(80.));

    // Note that the scroll vector will be affected by the pinch zoom scale.
    webview.notify_scroll_event(
        Scroll::Delta(WebViewVector::Device(DeviceVector2D::new(100., 100.))),
        WebViewPoint::Device(DevicePoint::zero()),
    );
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // The visual viewport size and offset is correct after the scroll event.
    assert_eq!(eval_visual_viewport("scale"), Some(5.));
    assert_eq!(eval_visual_viewport("width"), Some(100.));
    assert_eq!(eval_visual_viewport("height"), Some(100.));
    assert_eq!(eval_visual_viewport("offsetLeft"), Some(100.));
    assert_eq!(eval_visual_viewport("offsetTop"), Some(100.));
}

/// A [`ServoTest`] that processes `<meta viewport>` like a mobile browser, with the DOM
/// visual viewport exposed so that tests can read the page scale.
fn mobile_viewport_servo_test() -> ServoTest {
    ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.viewport_meta_enabled = true;
        preferences.dom_visual_viewport_enabled = true;
        builder.preferences(preferences)
    })
}

fn evaluate_number(servo_test: &ServoTest, webview: &WebView, script: &str) -> f64 {
    match evaluate_javascript(servo_test, webview.clone(), script) {
        Ok(JSValue::Number(number)) => number,
        other => panic!("{script} should evaluate to a number, not {other:?}"),
    }
}

#[track_caller]
fn assert_close(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 0.01,
        "{what} should be {expected}, not {actual}"
    );
}

/// Load `url` and wait until the scene shows it.
fn load_and_wait(servo_test: &ServoTest, webview: &WebView, url: &str) {
    let url = Url::parse(url).unwrap();
    webview.load(url.clone());
    let load_webview = webview.clone();
    servo_test.spin(move || {
        load_webview.url() != Some(url.clone()) ||
            load_webview.load_status() != LoadStatus::Complete
    });
    wait_for_webview_scene_to_be_up_to_date(servo_test, webview);
}

/// A page whose content, 1250px wide, is two and a half times as wide as the test's
/// 500px viewport, with `head` (such as a `<meta viewport>`) in its head.
fn wide_page(head: &str) -> Url {
    Url::parse(&format!(
        "data:text/html,<!DOCTYPE html>{head}\
        <body style='margin:0'><div style='width:1250px;height:100px'></div>"
    ))
    .unwrap()
}

#[test]
fn test_viewport_without_initial_scale_fits_wide_content() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(wide_page(""))
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // Without an `initial-scale`, the page opens zoomed out to its full width, as in
    // mobile browsers.
    assert_close(webview.pinch_zoom() as f64, 0.4, "pinch zoom");
    assert_close(
        webview.device_pixels_per_css_pixel().get() as f64,
        0.4,
        "device pixels per CSS pixel",
    );
    let scale = evaluate_number(&servo_test, &webview, "visualViewport.scale");
    assert_close(scale, 0.4, "visualViewport.scale");
    let width = evaluate_number(&servo_test, &webview, "visualViewport.width");
    assert_close(width, 1250., "visualViewport.width");
    let height = evaluate_number(&servo_test, &webview, "visualViewport.height");
    assert_close(height, 1250., "visualViewport.height");

    // The page keeps its layout: only the layout viewport grew.
    let inner_width = evaluate_number(&servo_test, &webview, "innerWidth");
    assert_close(inner_width, 500., "innerWidth");

    // The page background, green after the helper above, covers the whole zoomed-out
    // viewport, beyond the initial containing block (the top left 200x200 pixels).
    let image = webview
        .rendering_context()
        .read_to_image(DeviceIntRect::from_size(DeviceIntSize::new(500, 500)))
        .expect("Should be able to read image");
    assert_eq!(image.get_pixel(450, 450), &image::Rgba([0, 128, 0, 255]));
}

#[test]
fn test_viewport_zooms_out_from_initial_scale_to_content_width() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(wide_page(
            "<meta name=viewport content='width=device-width,initial-scale=1'>",
        ))
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // The page opens at its `initial-scale`, showing its initial containing block.
    assert_close(webview.pinch_zoom() as f64, 1., "pinch zoom at load");
    let width = evaluate_number(&servo_test, &webview, "visualViewport.width");
    assert_close(width, 500., "visualViewport.width at load");

    // Zooming out stops where the content's full width fits.
    webview.adjust_pinch_zoom(0.1, DevicePoint::new(250., 250.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(webview.pinch_zoom() as f64, 0.4, "pinch zoom zoomed out");
    let width = evaluate_number(&servo_test, &webview, "visualViewport.width");
    assert_close(width, 1250., "visualViewport.width zoomed out");
    let left = evaluate_number(&servo_test, &webview, "visualViewport.offsetLeft");
    assert_close(left, 0., "visualViewport.offsetLeft zoomed out");

    // Zooming in again works from there.
    webview.adjust_pinch_zoom(2., DevicePoint::new(0., 0.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(
        webview.pinch_zoom() as f64,
        0.8,
        "pinch zoom zoomed in again",
    );
}

#[test]
fn test_viewport_minimum_scale_limits_zooming_out() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(wide_page(
            "<meta name=viewport content='initial-scale=1,minimum-scale=0.8'>",
        ))
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    webview.adjust_pinch_zoom(0.1, DevicePoint::new(250., 250.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(webview.pinch_zoom() as f64, 0.8, "pinch zoom");
    let width = evaluate_number(&servo_test, &webview, "visualViewport.width");
    assert_close(width, 625., "visualViewport.width");

    // The page still scrolls sideways to the rest of its content.
    let scroll_x = evaluate_number(
        &servo_test,
        &webview,
        "window.scrollTo(10000, 0); window.scrollX",
    );
    assert_close(scroll_x, 625., "scrollX");
}

#[test]
fn test_viewport_zooms_out_to_a_quarter_without_minimum_scale() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <body style='margin:0'><div style='width:5000px;height:100px'></div>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // Content ten times as wide as the viewport opens at a quarter, not a tenth, and
    // the page scrolls sideways to the rest.
    assert_close(webview.pinch_zoom() as f64, 0.25, "pinch zoom");
    let width = evaluate_number(&servo_test, &webview, "visualViewport.width");
    assert_close(width, 2000., "visualViewport.width");
    let scroll_x = evaluate_number(
        &servo_test,
        &webview,
        "window.scrollTo(10000, 0); window.scrollX",
    );
    assert_close(scroll_x, 3000., "scrollX");
}

#[test]
fn test_viewport_user_zoom_survives_a_new_viewport_meta() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(wide_page(
            "<meta name=viewport content='width=device-width,initial-scale=1'>",
        ))
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    webview.adjust_pinch_zoom(0.5, DevicePoint::new(0., 0.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(
        webview.pinch_zoom() as f64,
        0.5,
        "pinch zoom after zooming out",
    );

    // A `<meta viewport>` the page adds later changes the initial containing block and the
    // layout viewport, but not the scale the user chose.
    let _ = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "let meta = document.createElement('meta'); meta.name = 'viewport'; \
         meta.content = 'width=device-width,initial-scale=2'; document.head.append(meta);",
    );
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(
        webview.pinch_zoom() as f64,
        0.5,
        "pinch zoom after the new meta",
    );
    let inner_width = evaluate_number(&servo_test, &webview, "innerWidth");
    assert_close(inner_width, 250., "innerWidth at initial-scale=2");
}

#[test]
fn test_viewport_hidden_horizontal_overflow_does_not_zoom_out() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(wide_page("<style>body{overflow-x:hidden}</style>"))
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    assert_close(webview.pinch_zoom() as f64, 1., "pinch zoom");
    webview.adjust_pinch_zoom(0.1, DevicePoint::new(250., 250.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(
        webview.pinch_zoom() as f64,
        1.,
        "pinch zoom after zooming out",
    );
}

#[test]
fn test_viewport_hidden_vertical_overflow_does_not_zoom_out() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(wide_page(
            "<style>body{overflow-y:hidden}</style>\
            <div style='position:absolute;top:600px;width:500px;height:600px;background:red'>\
            </div>",
        ))
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // Zoomed out, the larger layout viewport would show the red box below the initial
    // containing block, which the page hides (at 0.4 it would cover y 240 to 480).
    assert_close(webview.pinch_zoom() as f64, 1., "pinch zoom");
    let image = webview
        .rendering_context()
        .read_to_image(DeviceIntRect::from_size(DeviceIntSize::new(500, 500)))
        .expect("Should be able to read image");
    assert_ne!(image.get_pixel(100, 400), &image::Rgba([255, 0, 0, 255]));
}

#[test]
fn test_viewport_does_not_zoom_out_to_overflow_on_the_left() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html><html dir=rtl>\
                <body style='margin:0'><div style='width:1250px;height:100px'></div>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // Right-to-left content overflows to the left, where the page cannot scroll: zooming
    // out would show only empty space to the right.
    assert_close(webview.pinch_zoom() as f64, 1., "pinch zoom");
}

#[test]
fn test_desktop_pinch_zoom_survives_navigation() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<!DOCTYPE html><body>first").unwrap())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // Without `<meta viewport>` processing, pinch zoom stays as before: a magnifier that
    // the next document keeps.
    webview.adjust_pinch_zoom(2., DevicePoint::new(0., 0.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    load_and_wait(
        &servo_test,
        &webview,
        "data:text/html,<!DOCTYPE html><body>second",
    );
    assert_close(
        webview.pinch_zoom() as f64,
        2.,
        "pinch zoom after navigating",
    );
}

#[test]
fn test_viewport_fitting_content_at_a_fractional_width_is_not_zoomed() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <meta name=viewport content='width=device-width,initial-scale=1'>\
                <body style='margin:0'><div style='height:3000px'></div>",
            )
            .unwrap(),
        )
        .build();
    // At 130%, the viewport is 384.6 CSS pixels wide, which app units round.
    webview.set_page_zoom(1.3);
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // Content that fits the viewport leaves nothing to zoom out to, so a scroll moves the
    // page, not a pinch zoom viewport magnified a hair above 1.
    webview.notify_scroll_event(
        Scroll::Delta(WebViewVector::Device(DeviceVector2D::new(0., 100.))),
        WebViewPoint::Device(DevicePoint::new(250., 250.)),
    );
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    let offset_top = evaluate_number(&servo_test, &webview, "visualViewport.offsetTop");
    assert_eq!(offset_top, 0., "visualViewport.offsetTop");
    let scroll_y = evaluate_number(&servo_test, &webview, "scrollY");
    assert!(scroll_y > 0., "scrollY should be positive, not {scroll_y}");
}

#[test]
fn test_viewport_script_scroll_to_the_top_brings_the_visual_viewport_along() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <meta name=viewport content='width=device-width,initial-scale=1'>\
                <body style='margin:0'><div style='width:1250px;height:5000px'></div>",
            )
            .unwrap(),
        )
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    // At its initial scale the page shows the top left of a layout viewport 2.5 times as
    // large, so scrolling down first moves the visual viewport within it, then the page.
    for _ in 0..4 {
        webview.notify_scroll_event(
            Scroll::Delta(WebViewVector::Device(DeviceVector2D::new(0., 500.))),
            WebViewPoint::Device(DevicePoint::new(250., 250.)),
        );
        wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    }
    let offset_top = evaluate_number(&servo_test, &webview, "visualViewport.offsetTop");
    assert_close(offset_top, 750., "visualViewport.offsetTop after scrolling");

    // A script scroll to the top, like a scroll-to-top button, shows the page's top again,
    // so nothing is left to scroll up to.
    let _ = evaluate_javascript(&servo_test, webview.clone(), "window.scrollTo(0, 0)");
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    let offset_top = evaluate_number(&servo_test, &webview, "visualViewport.offsetTop");
    assert_close(
        offset_top,
        0.,
        "visualViewport.offsetTop after scrolling to the top",
    );
    assert_eq!(
        webview.can_scroll_up_at_point(WebViewPoint::Device(DevicePoint::new(250., 250.))),
        Some(false)
    );
}

#[test]
fn test_viewport_scale_and_description_reset_on_navigation() {
    let servo_test = mobile_viewport_servo_test();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(wide_page(""))
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(
        webview.pinch_zoom() as f64,
        0.4,
        "pinch zoom of the wide page",
    );

    // A narrow page opens at 100%, whatever the previous page's scale was.
    let narrow_page = "data:text/html,<!DOCTYPE html><body>narrow";
    load_and_wait(&servo_test, &webview, narrow_page);
    assert_close(
        webview.pinch_zoom() as f64,
        1.,
        "pinch zoom of the narrow page",
    );

    // A zoom the user chose does not carry over to the next document either.
    webview.adjust_pinch_zoom(3., DevicePoint::new(0., 0.));
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
    assert_close(
        webview.pinch_zoom() as f64,
        3.,
        "pinch zoom after zooming in",
    );
    load_and_wait(&servo_test, &webview, &format!("{narrow_page}&again"));
    assert_close(
        webview.pinch_zoom() as f64,
        1.,
        "pinch zoom after navigating",
    );

    // Nor does a previous document's `<meta viewport>`.
    load_and_wait(
        &servo_test,
        &webview,
        "data:text/html,<!DOCTYPE html><meta name=viewport content='initial-scale=2'>",
    );
    assert_close(
        webview.pinch_zoom() as f64,
        2.,
        "pinch zoom with initial-scale=2",
    );
    load_and_wait(&servo_test, &webview, &format!("{narrow_page}&third"));
    assert_close(
        webview.pinch_zoom() as f64,
        1.,
        "pinch zoom without a viewport meta",
    );
    let inner_width = evaluate_number(&servo_test, &webview, "innerWidth");
    assert_close(inner_width, 500., "innerWidth without a viewport meta");
}

#[test]
fn test_webview_load_with_headers() {
    let servo_test = ServoTest::new();
    let request_count = Arc::new(AtomicUsize::new(0));
    let request_count_clone = request_count.clone();

    let mut headers = HeaderMap::new();
    headers.append(HeaderName::from_static("world"), "hello".parse().unwrap());
    headers.append(HeaderName::from_static("second"), "header".parse().unwrap());
    headers.append(
        HeaderName::from_static("accept-encoding"),
        "customzip".parse().unwrap(),
    );
    static MESSAGE: &'static [u8] = b"<!DOCTYPE html>\nHello";
    let handler =
        move |req: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            if req.uri().path() == "/favicon.ico" {
                return;
            }
            if request_count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 {
                let headers = req.headers();
                assert_eq!(
                    headers.get("world"),
                    Some(&HeaderValue::from_static("hello"))
                );
                assert_eq!(
                    headers.get("second"),
                    Some(&HeaderValue::from_static("header"))
                );

                // headers should be added if they already exist.
                assert!(
                    headers
                        .get_all("accept-encoding")
                        .iter()
                        .contains(&HeaderValue::from_static("customzip"))
                );
                assert!(headers.get_all("accept-encoding").iter().count() > 1);
            } else {
                *response.body_mut() = make_body(MESSAGE.to_vec());
            }
        };
    let (server, url) = make_server(handler);

    let delegate = Rc::new(WebViewDelegateImpl::default());

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url.url().into_url())
        .build();

    {
        let delegate = delegate.clone();
        servo_test.spin(move || !delegate.url_changed.get());
    }

    let urlrequest = UrlRequest::new(url.url().into_url()).headers(headers);
    webview.load_request(urlrequest);
    {
        let request_count = request_count.clone();
        servo_test.spin(move || request_count.load(std::sync::atomic::Ordering::SeqCst) < 2);
    }
    assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    server.close();
}

#[test]
fn test_console_log_and_error_ordering() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());

    let _webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!doctype html><script>\
                    console.log('Hello');\
                    DocumentFragment.prototype.querySelector.call(document, 'body');\
                </script>",
            )
            .unwrap(),
        )
        .build();

    // Wait until both messages have arrived through the embedder channel.
    let captured = delegate.clone();
    servo_test.spin(move || captured.console_messages.borrow().len() < 2);

    let messages = delegate.console_messages.borrow();
    assert_eq!(
        messages.len(),
        2,
        "Expected exactly 2 console messages, got: {messages:?}"
    );

    // The console.log("Hello") must arrive first.
    assert!(
        messages[0].1.contains("Hello"),
        "Expected first message to contain 'Hello', got: {:?}",
        messages[0].1
    );

    // The uncaught TypeError must arrive second.
    assert!(
        messages[1].1.contains("DocumentFragment") || messages[1].1.contains("querySelector"),
        "Expected second message to contain error info, got: {:?}",
        messages[1].1
    );
}

#[test]
fn test_preferences_change() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());

    let test_page =
        Url::parse("data:text/html,<div id=\"target\" style=\"backdrop-filter: sepia(1)\"></div>")
            .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    assert_eq!(
        // The backdrop-filter style is feature flagged by the layout_css_backdrop_filter_enabled
        // preference, so when it is disabled, the backdrop-filter style specified in the
        // stylesheet won't parse and the computed value undefined
        Ok(JSValue::Array(vec![
            JSValue::String(String::new()),
            JSValue::String(String::new())
        ])),
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "let old_value = target.style.getPropertyValue('backdrop-filter');
            target.style.backdropFilter = 'sepia(1)';
            let new_value = target.style.getPropertyValue('backdrop-filter');
            [old_value, new_value]"
        )
    );

    servo_test
        .servo()
        .set_preference("layout_css_backdrop_filter_enabled", PrefValue::Bool(true));

    webview.reload();

    assert_eq!(
        // When layout_css_backdrop_filter_enabled is enabled, the backdrop-filter style specified
        // in the stylesheet will parse and the computed value will be that value
        Ok(JSValue::Array(vec![
            JSValue::String("sepia(1)".to_string()),
            JSValue::String("opacity(0.5)".to_string())
        ])),
        evaluate_javascript(
            &servo_test,
            webview,
            "let old_value = target.style.getPropertyValue('backdrop-filter');
            target.style.backdropFilter = 'opacity(0.5)';
            let new_value = target.style.getPropertyValue('backdrop-filter');
            [old_value, new_value]"
        )
    );
}

#[test]
fn test_fullscreen() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());

    let test_page = Url::parse(
        "data:text/html,\
        <button onclick='this.requestFullscreen()'>click</button>\
        <a href=about:blank>click</a>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    click_at_point(&webview, Point2D::new(10., 10.), MouseButton::Primary);

    let captured = delegate.clone();
    servo_test.spin(move || !captured.fullscreen.get());

    assert!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "document.querySelector('a').click();"
        )
        .is_ok()
    );

    let captured = delegate.clone();
    servo_test.spin(move || captured.fullscreen.get());
}

#[test]
fn test_webview_title_updates_when_document_title_is_updated() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let test_page = Url::parse(
        "data:text/html,\
        <script>document.title='Success';</script>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();

    // Wait for the page to load
    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    assert_eq!(webview.page_title().as_deref(), Some("Success"));
}

#[test]
fn test_webview_title_updates_when_title_element_is_created_from_javascript() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let test_page = Url::parse(
        "data:text/html,\
        <body>\
        <script>\
        let title = document.createElement('title');\
        title.textContent = 'Success';\
        document.body.appendChild(title);\
        </script>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();

    // Wait for the page to load
    let load_webview = webview.clone();
    servo_test.spin(move || load_webview.load_status() != LoadStatus::Complete);

    assert_eq!(webview.page_title().as_deref(), Some("Success"));
}

#[test]
fn test_webview_clear_history() {
    let session_history_changed = Rc::new(Cell::new(false));
    let entries = Rc::new(RefCell::new(vec![]));
    struct MyDelegate {
        session_history_changed: Rc<Cell<bool>>,
        entries: Rc<RefCell<Vec<Url>>>,
    }
    impl WebViewDelegate for MyDelegate {
        fn notify_history_changed(&self, _webview: WebView, entries: Vec<Url>, _current: usize) {
            self.session_history_changed.set(true);
            *self.entries.borrow_mut() = entries;
        }
    }

    let servo_test = ServoTest::new();
    let delegate = Rc::new(MyDelegate {
        session_history_changed: session_history_changed.clone(),
        entries: entries.clone(),
    });

    let url_1 = Url::parse("data:text/html,<body><title>Success</title></body>").unwrap();
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url_1)
        .build();
    {
        let webview = webview.clone();
        servo_test.spin(move || webview.page_title() != Some("Success".into()));
    }
    let second_url =
        Url::parse("data:text/html,<script>document.title='Success2';</script>").unwrap();
    webview.load(second_url.clone());
    {
        let webview = webview.clone();
        servo_test.spin(move || webview.page_title() != Some("Success2".into()));
    }

    webview.load(Url::parse("data:text/html,<script>document.title='Success3';</script>").unwrap());
    {
        let webview = webview.clone();
        servo_test.spin(move || webview.page_title() != Some("Success3".into()));
    }

    assert!(webview.can_go_back());

    webview.go_back(1);
    {
        let webview = webview.clone();
        servo_test.spin(move || webview.page_title() != Some("Success2".into()));
    }

    session_history_changed.set(false);
    entries.borrow_mut().clear();
    webview.clear_session_history();

    servo_test.spin(move || !session_history_changed.get());

    assert!(!webview.can_go_back());
    assert!(!webview.can_go_forward());
    assert_eq!(&*entries.borrow(), &vec![second_url]);
}

#[test]
fn test_hide_animating_webview() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(Url::parse("data:text/html,<script>(function frame() { requestAnimationFrame(frame) })();</script>").unwrap())
        .build();

    // Show the WebView and wait for it to start animating.
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
    servo_test.spin(|| !webview.animating());

    webview.hide();
    servo_test.spin(|| webview.animating());
}

#[test]
fn test_svg_presentation_attribute_var_resolves() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <style>:root{--brand:%23ff7000;--chain:var(--brand);--gx:280px}</style>\
                <svg><rect id=attr fill='var(--brand)'></rect>\
                <rect id=chained fill='var(--chain)'></rect>\
                <rect id=literal fill='%23ff7000'></rect>\
                <rect id=stroken stroke='var(--chain)'></rect>\
                <rect id=geom x='var(--gx)' width='10' height='10'></rect>\
                <rect id=inherited fill='inherit'></rect></svg>",
            )
            .unwrap(),
        )
        .build();

    let computed = |id: &str, property: &str| {
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            format!("getComputedStyle(document.getElementById(\"{id}\")).{property}"),
        )
    };
    let literal_fill = computed("literal", "fill");

    // A var() reference in a presentation attribute computes like the
    // literal value it resolves to, directly and through another custom
    // property, for fill and stroke alike (SVG 2 §Styling, css-variables).
    assert_eq!(computed("attr", "fill"), literal_fill);
    assert_eq!(computed("chained", "fill"), literal_fill);
    assert_eq!(computed("stroken", "stroke"), literal_fill);

    // Geometry presentation attributes resolve var() the same way.
    assert_eq!(computed("geom", "x"), Ok(JSValue::String("280px".into())));

    // CSS-wide keywords parse in presentation attributes too; `inherit`
    // takes the inherited fill, which is initial black here.
    assert_eq!(
        computed("inherited", "fill"),
        Ok(JSValue::String("rgb(0, 0, 0)".into()))
    );
}

#[test]
fn test_svg_document_styles_paint() {
    // A chart-style SVG: paints and text styles come from the document's
    // stylesheets through custom properties and class rules, none of which
    // survive into the serialized subtree the SVG rasterizer consumes.
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <style>\
                :root{--surface:%2314181c;--direct:%23e8e2d6;--brand:%23ff7000;--gx:280px;\
                --chain-label:var(--direct);--chain-brand:var(--brand)}\
                body{margin:0;background:var(--surface)}\
                svg{width:500px;height:500px;display:block}\
                .bar{fill:var(--chain-brand)}\
                .tick{fill:var(--chain-label);font-size:32px}\
                .upper{text-transform:uppercase;fill:var(--direct);font-size:32px}\
                </style><svg viewBox='0 0 500 500'>\
                <g data-marks>\
                <rect x='20' y='20' width='80' height='200' fill='var(--brand)'/>\
                <rect class='bar' x='140' y='20' width='80' height='200'/>\
                <rect x='var(--gx)' y='20' width='80' height='200' fill='var(--brand)'/>\
                </g><g data-labels>\
                <text class='tick' x='260' y='120'>M</text>\
                <text class='upper' x='20' y='320'>Score</text>\
                <text x='20' y='400' fill='var(--direct)' font-size='32px'>SCORE</text>\
                </g></svg>",
            )
            .unwrap(),
        )
        .build();

    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    // The rendering-ready helper paints the body green to force a frame;
    // clear it again so the page background is the stylesheet's.
    let _ = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.body.style.background = ''",
    );

    // The SVG rasterizes asynchronously; wait for its first bar to land
    // before reading pixels.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);
        let shot = webview
            .rendering_context()
            .read_to_image(DeviceIntRect::from_size(DeviceIntSize::new(500, 500)))
            .expect("Should be able to read image");
        if shot.get_pixel(60, 120) == &image::Rgba([255, 112, 0, 255]) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "SVG raster never landed; pixels: {:?}",
            shot.get_pixel(60, 120)
        );
    }
    wait_for_webview_scene_to_be_up_to_date(&servo_test, &webview);

    let image = webview
        .rendering_context()
        .read_to_image(DeviceIntRect::from_size(DeviceIntSize::new(500, 500)))
        .expect("Should be able to read image");

    // Bars paint in the brand color whether their fill is a presentation
    // attribute with var() or a class rule with a chained var().
    let brand = image::Rgba([255, 112, 0, 255]);
    assert_eq!(
        *image.get_pixel(60, 120),
        brand,
        "fill attribute with var()"
    );
    assert_eq!(
        *image.get_pixel(180, 120),
        brand,
        "class rule with chained var()"
    );
    assert_eq!(
        *image.get_pixel(320, 120),
        brand,
        "geometry attribute with var()"
    );

    // The page background resolves through var() as well.
    assert_eq!(*image.get_pixel(10, 250), image::Rgba([20, 24, 28, 255]));

    // Class-styled SVG text is visible on the dark card.
    let text_is_bright = || {
        (260..340)
            .flat_map(|x| (60..130).map(move |y| (x, y)))
            .map(|(x, y)| image.get_pixel(x, y))
            .any(|pixel| pixel[0] > 150 && pixel[1] > 150 && pixel[2] > 150)
    };
    assert!(text_is_bright(), "class-styled SVG text should be visible");

    // text-transform:uppercase paints identically to text authored
    // uppercase; the rasterizer cannot apply it, so the serialization must.
    // Both bands must contain text first, so the comparison cannot pass on
    // two empty bands.
    let band_has_text = |offset: u32| {
        (20..260)
            .flat_map(move |x| (288..336).map(move |y| (x, y + offset)))
            .map(|(x, y)| image.get_pixel(x, y))
            .any(|pixel| pixel[0] > 150 && pixel[1] > 150 && pixel[2] > 150)
    };
    assert!(band_has_text(0), "transformed label should be visible");
    assert!(band_has_text(80), "authored label should be visible");

    for y in 288..336 {
        for x in 20..260 {
            assert_eq!(
                image.get_pixel(x, y),
                image.get_pixel(x, y + 80),
                "uppercase transform at ({x}, {y})"
            );
        }
    }
}

#[test]
fn test_about_memory_page_loads() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    // Create a test page containing a custom MARKER
    let test_page = Url::parse(
        "data:text/html,\
        <body>\
        <h1>MARKER</h1>\
        <script>\
        let title = document.createElement('title');\
        title.textContent = 'Success';\
        document.body.appendChild(title);\
        </script>",
    )
    .expect("Data URL failed to build");

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(test_page.clone())
        .build();

    // Wait for the page to load
    servo_test.spin(|| webview.load_status() != LoadStatus::Complete);

    let about_memory_page = Url::parse("about:memory").expect("about:memory URL failed to build");
    let about_memory_webview =
        WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
            .delegate(delegate.clone())
            .url(about_memory_page.clone())
            .build();

    // Wait for about:memory to load
    servo_test.spin(|| about_memory_webview.load_status() != LoadStatus::Complete);

    // Click the "Measure" button
    assert!(
        evaluate_javascript(
            &servo_test,
            about_memory_webview.clone(),
            "document.querySelector('#startButton').click();"
        )
        .is_ok()
    );

    // Spin until you find a report entry that contains the custom MARKER. Each report's heading
    // contains the document's URL. Since we placed the MARKER in a data: URL, it will be embedded
    // in the report's heading.
    servo_test.spin(|| {
        match evaluate_javascript(
            &servo_test,
            about_memory_webview.clone(),
            r#"Array.from(document.querySelectorAll('#reports .process h4')).some(heading => heading.textContent.includes('MARKER'))"#
        )
        .expect("failed to evaluate javascript")
        {
            Boolean(true) => false,
            Boolean(false) => true,
            value => panic!("unexpected JSValue: {value:?}"),
        }
    });
}

#[test]
fn test_favicon_cleared_and_restored_on_history_traversal() {
    let servo_test = ServoTest::new();
    static PAGE_WITHOUT_FAVICON: &'static [u8] = b"<!DOCTYPE html>\nPage without favicon";
    static PAGE_WITH_FAVICON: &'static [u8] = b"<!DOCTYPE html>\
        <!-- This is a 2x2 red square image -->
        <link rel=\"icon\" href=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAYAAABytg0kAAAAEklEQVQIW2P8z8AARAwMjDAGACwBA/+8RVWvAAAAAElFTkSuQmCC\">
        Page with favicon";
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let body = match request.uri().path() {
                "/with-icon" => PAGE_WITH_FAVICON,
                "/without-icon" => PAGE_WITHOUT_FAVICON,
                "/favicon.ico" => {
                    *response.status_mut() = StatusCode::NOT_FOUND;
                    return;
                },
                _ => unreachable!("Asked for unknown URL"),
            };
            *response.body_mut() = make_body(body.to_vec());
        };
    let (server, url) = make_server(handler);

    let with_icon_url = url.join("/with-icon").unwrap().into_url();
    let without_icon_url = url.join("/without-icon").unwrap().into_url();

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(with_icon_url.clone())
        .build();
    servo_test
        .spin(|| webview.favicon().is_none() || webview.url().as_ref() != Some(&with_icon_url));

    // Loading the page without a favicon should clear it.
    webview.load(without_icon_url.clone());
    servo_test
        .spin(|| webview.favicon().is_some() || webview.url().as_ref() != Some(&without_icon_url));

    // Traversing history to the previous page should load the icon again.
    webview.go_back(1);
    servo_test
        .spin(|| webview.favicon().is_none() || webview.url().as_ref() != Some(&with_icon_url));

    // Traversing history to the next page should clear the icon again.
    webview.go_forward(1);
    servo_test
        .spin(|| webview.favicon().is_some() || webview.url().as_ref() != Some(&without_icon_url));

    let _ = server.close();
}

#[test]
fn test_favicon_fallback_to_favicon_ico() {
    let servo_test = ServoTest::new();
    static PAGE_WITHOUT_FAVICON: &'static [u8] = b"<!DOCTYPE html>\nPage without favicon";
    static RED_SQUARE_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xb6, 0x0d, 0x24, 0x00, 0x00, 0x00, 0x12, 0x49, 0x44, 0x41, 0x54, 0x08, 0x5b, 0x63, 0xfc,
        0xcf, 0xc0, 0x00, 0x44, 0x0c, 0x0c, 0x8c, 0x30, 0x06, 0x00, 0x2c, 0x01, 0x03, 0xff, 0xbc,
        0x45, 0x55, 0xaf, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let handler =
        move |request: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            let body = match request.uri().path() {
                "/without-icon" => PAGE_WITHOUT_FAVICON,
                "/favicon.ico" => {
                    *response.status_mut() = StatusCode::OK;
                    response.headers_mut().insert(
                        hyper::header::CONTENT_TYPE,
                        HeaderValue::from_static("image/png"),
                    );
                    RED_SQUARE_PNG
                },
                _ => unreachable!("Asked for unknown URL"),
            };
            *response.body_mut() = make_body(body.to_vec());
        };
    let (server, url) = make_server(handler);

    let without_icon_url = url.join("/without-icon").unwrap().into_url();

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(without_icon_url.clone())
        .build();

    // The page has no <link rel="icon">, but /favicon.ico should be fetched as a fallback.
    servo_test
        .spin(|| webview.favicon().is_none() || webview.url().as_ref() != Some(&without_icon_url));
    assert!(webview.favicon().is_some());

    let _ = server.close();
}
