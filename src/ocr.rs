//! Native macOS Apple Vision OCR (`VNRecognizeTextRequest`) for screenshot text extraction.
//!
//! Uses Apple's built-in `Vision.framework` directly over Objective-C FFI with zero external
//! crates. Runs off the UI thread via a lightweight background worker queue (`OcrWorker`),
//! persists recognized text into SQLite + FTS5, and notifies the UI handle when ready.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use rune::AppHandle;

use crate::store::HistoryStore;
use crate::ui::ClippyState;

/// Background queue handle for asynchronous Apple Vision OCR jobs.
#[derive(Clone)]
pub struct OcrQueue {
    tx: Sender<(u64, PathBuf)>,
}

impl OcrQueue {
    /// Spawns a single low-priority background thread that processes screenshot OCR jobs
    /// sequentially, updates SQLite + FTS5, and nudges the UI if the item is visible.
    pub fn spawn(store: HistoryStore, handle: AppHandle<ClippyState>) -> Self {
        let (tx, rx) = mpsc::channel::<(u64, PathBuf)>();
        std::thread::Builder::new()
            .name("clippy-vision-ocr".into())
            .spawn(move || {
                while let Ok((clip_id, path)) = rx.recv() {
                    if !path.exists() {
                        store.update_image_ocr(clip_id, None);
                        continue;
                    }
                    let text = recognize_text_from_png(&path);
                    store.update_image_ocr(clip_id, text.as_deref());
                    handle.update(move |state, _| {
                        state.on_image_ocr_updated(clip_id);
                    });
                }
            })
            .expect("spawn clippy-vision-ocr worker");
        Self { tx }
    }

    /// Enqueues an image clip for background Vision OCR (non-blocking).
    pub fn enqueue(&self, clip_id: u64, blob_path: PathBuf) {
        if !blob_path.as_os_str().is_empty() {
            let _ = self.tx.send((clip_id, blob_path));
        }
    }
}

/// Runs Apple Vision `VNRecognizeTextRequest` on a PNG file on disk.
pub fn recognize_text_from_png(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    recognize_text_from_bytes(&bytes)
}

/// Runs Apple Vision `VNRecognizeTextRequest` on in-memory PNG/TIFF/JPEG bytes.
pub fn recognize_text_from_bytes(image_bytes: &[u8]) -> Option<String> {
    if image_bytes.is_empty() {
        return None;
    }
    imp::recognize_text_from_bytes(image_bytes)
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ptr;

    use rune_objc::foundation::{NSArray, NSData};
    use rune_objc::{
        AnyObject, BOOL, NSString, autoreleasepool, class, from_objc_bool, msg_send, objc_bool,
    };

    // Anchor a real Vision symbol so the linker always links Vision.framework even under dead-strip.
    #[link(name = "Vision", kind = "framework")]
    unsafe extern "C" {
        static VNErrorDomain: *const AnyObject;
    }

    struct OwnedObj(*mut AnyObject);

    impl Drop for OwnedObj {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _: () = msg_send![self.0, release];
                }
            }
        }
    }

    #[inline(never)]
    fn ensure_vision_linked() {
        unsafe {
            let _ = ptr::read_volatile(&raw const VNErrorDomain);
        }
    }

    pub fn recognize_text_from_bytes(image_bytes: &[u8]) -> Option<String> {
        ensure_vision_linked();
        autoreleasepool(|| unsafe {
            let data = NSData::with_bytes(image_bytes);

            let req_alloc: *mut AnyObject = msg_send![class!(VNRecognizeTextRequest), alloc];
            let req_ptr: *mut AnyObject = msg_send![req_alloc, init];
            if req_ptr.is_null() {
                return None;
            }
            let req = OwnedObj(req_ptr);

            // VNRequestTextRecognitionLevelAccurate = 0
            let _: () = msg_send![req.0, setRecognitionLevel: 0isize];
            let _: () = msg_send![req.0, setUsesLanguageCorrection: objc_bool(true)];

            let opts: *mut AnyObject = msg_send![class!(NSDictionary), dictionary];
            let h_alloc: *mut AnyObject = msg_send![class!(VNImageRequestHandler), alloc];
            let h_ptr: *mut AnyObject =
                msg_send![h_alloc, initWithData: data.as_objc_ptr(), options: opts];
            if h_ptr.is_null() {
                return None;
            }
            let handler = OwnedObj(h_ptr);

            let req_ptrs = [req.0.cast_const()];
            let requests = NSArray::from_ptrs(&req_ptrs);
            let mut err: *mut AnyObject = ptr::null_mut();
            let ok: BOOL = msg_send![
                handler.0,
                performRequests: requests.as_objc_ptr(),
                error: &mut err
            ];
            if !from_objc_bool(ok) {
                return None;
            }

            let results: *mut AnyObject = msg_send![req.0, results];
            if results.is_null() {
                return None;
            }
            let count: usize = msg_send![results, count];
            if count == 0 {
                return None;
            }

            let mut lines = Vec::with_capacity(count);
            for idx in 0..count {
                let obs: *mut AnyObject = msg_send![results, objectAtIndex: idx];
                if obs.is_null() {
                    continue;
                }
                let candidates: *mut AnyObject = msg_send![obs, topCandidates: 1usize];
                if candidates.is_null() {
                    continue;
                }
                let top: *mut AnyObject = msg_send![candidates, firstObject];
                if top.is_null() {
                    continue;
                }
                let str_ptr: *mut AnyObject = msg_send![top, string];
                if let Some(ns) = NSString::retain_ptr(str_ptr) {
                    let line = ns.to_string();
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        lines.push(trimmed.to_owned());
                    }
                }
            }

            if lines.is_empty() {
                None
            } else {
                Some(lines.join("\n"))
            }
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub fn recognize_text_from_bytes(_image_bytes: &[u8]) -> Option<String> {
        None
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGBitmapContextCreateImage(ctx: *mut c_void) -> *mut c_void;
        fn CGContextSetRGBFillColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
        fn CGContextFillRect(ctx: *mut c_void, rect: CGRect);
        fn CGContextSetTextPosition(ctx: *mut c_void, x: f64, y: f64);
        fn CGContextRelease(ctx: *mut c_void);
        fn CGImageRelease(img: *mut c_void);
    }

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        static kCTFontAttributeName: *const c_void;
        static kCTForegroundColorFromContextAttributeName: *const c_void;
        fn CTFontCreateWithName(name: *const c_void, size: f64, matrix: *const c_void) -> *mut c_void;
        fn CTLineCreateWithAttributedString(attr_str: *const c_void) -> *mut c_void;
        fn CTLineDraw(line: *const c_void, ctx: *mut c_void);
    }

    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageDestinationCreateWithData(
            data: *mut c_void,
            uti: *const c_void,
            count: usize,
            options: *const c_void,
        ) -> *mut c_void;
        fn CGImageDestinationAddImage(dest: *mut c_void, img: *mut c_void, props: *const c_void);
        fn CGImageDestinationFinalize(dest: *mut c_void) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external: bool,
        ) -> *mut c_void;
        fn CFDictionaryCreate(
            alloc: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_cb: *const c_void,
            val_cb: *const c_void,
        ) -> *mut c_void;
        fn CFAttributedStringCreate(
            alloc: *const c_void,
            str_ref: *const c_void,
            attrs: *const c_void,
        ) -> *mut c_void;
        fn CFDataCreateMutable(alloc: *const c_void, capacity: isize) -> *mut c_void;
        fn CFDataGetLength(data: *const c_void) -> isize;
        fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
        fn CFRelease(cf: *const c_void);
    }

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;

    unsafe fn cf_str(s: &str) -> *mut c_void {
        unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                s.as_ptr(),
                s.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                false,
            )
        }
    }

    /// Thread-safe CoreGraphics + CoreText + ImageIO PNG renderer (never touches AppKit main thread).
    fn render_text_png(label: &str) -> Vec<u8> {
        unsafe {
            let w: usize = 560;
            let h: usize = 140;
            let cs = CGColorSpaceCreateDeviceRGB();
            let ctx = CGBitmapContextCreate(
                ptr::null_mut(),
                w,
                h,
                8,
                w * 4,
                cs,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            );
            assert!(!ctx.is_null(), "CGBitmapContextCreate failed");

            CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
            CGContextFillRect(
                ctx,
                CGRect {
                    origin: CGPoint { x: 0.0, y: 0.0 },
                    size: CGSize { width: w as f64, height: h as f64 },
                },
            );

            CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 1.0);
            let font_name = cf_str("Helvetica-Bold");
            let font = CTFontCreateWithName(font_name, 46.0, ptr::null());
            let keys = [kCTFontAttributeName, kCTForegroundColorFromContextAttributeName];
            let vals = [font.cast_const(), kCFBooleanTrue];
            let attrs = CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                2,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            );
            let text_cf = cf_str(label);
            let attr_str = CFAttributedStringCreate(ptr::null(), text_cf, attrs);
            let line = CTLineCreateWithAttributedString(attr_str);

            CGContextSetTextPosition(ctx, 28.0, 50.0);
            CTLineDraw(line, ctx);

            let cg_img = CGBitmapContextCreateImage(ctx);
            let png_data = CFDataCreateMutable(ptr::null(), 0);
            let uti_png = cf_str("public.png");
            let dest = CGImageDestinationCreateWithData(png_data, uti_png, 1, ptr::null());
            CGImageDestinationAddImage(dest, cg_img, ptr::null());
            assert!(CGImageDestinationFinalize(dest), "PNG encode failed");

            let len = CFDataGetLength(png_data) as usize;
            let bytes = std::slice::from_raw_parts(CFDataGetBytePtr(png_data), len).to_vec();

            CFRelease(dest);
            CFRelease(uti_png);
            CFRelease(png_data);
            CGImageRelease(cg_img);
            CFRelease(line);
            CFRelease(attr_str);
            CFRelease(text_cf);
            CFRelease(attrs);
            CFRelease(font);
            CFRelease(font_name);
            CGContextRelease(ctx);
            CGColorSpaceRelease(cs);
            bytes
        }
    }

    #[test]
    fn apple_vision_recognizes_text_from_rendered_png() {
        let png = render_text_png("CLIPPY VISION 2026");
        let recognized = recognize_text_from_bytes(&png).expect("Vision should extract text");
        let upper = recognized.to_uppercase();
        assert!(
            upper.contains("CLIPPY") && upper.contains("2026"),
            "unexpected Vision OCR output: {recognized:?}"
        );
    }
}
