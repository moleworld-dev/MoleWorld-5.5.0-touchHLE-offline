/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! EAGL.

use crate::dyld::{ConstantExports, HostConstant};
use crate::frameworks::core_animation::ca_eagl_layer::{
    find_fullscreen_eagl_layer_and_rotation, get_pixels_vec_for_presenting, present_pixels,
};
use crate::frameworks::core_graphics::{CGRect, CGSize};
use crate::frameworks::foundation::ns_string::get_static_str;
use crate::frameworks::foundation::NSUInteger;
use crate::gles::gles11_raw as gles11; // constants only
use crate::gles::gles11_raw::types::*;
use crate::gles::present::{present_frame, FpsCounter};
use crate::gles::{create_gles1_ctx, gles1_on_gl2, GLESContext, GLES};
use crate::matrix::Matrix;
use crate::mem::MutPtr;
use crate::objc::{id, msg, nil, objc_classes, release, retain, ClassExports, HostObject};
use crate::options::Options;
use crate::Environment;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

// These are used by the EAGLDrawable protocol implemented by CAEAGLayer.
// Since these have the ABI of constant symbols rather than literal constants,
// the values shouldn't matter, and haven't been checked against real iPhone OS.
pub const kEAGLDrawablePropertyColorFormat: &str = "ColorFormat";
pub const kEAGLDrawablePropertyRetainedBacking: &str = "RetainedBacking";
pub const kEAGLColorFormatRGBA8: &str = "RGBA8";
pub const kEAGLColorFormatRGB565: &str = "RGB565";

pub const CONSTANTS: ConstantExports = &[
    (
        "_kEAGLDrawablePropertyColorFormat",
        HostConstant::NSString(kEAGLDrawablePropertyColorFormat),
    ),
    (
        "_kEAGLDrawablePropertyRetainedBacking",
        HostConstant::NSString(kEAGLDrawablePropertyRetainedBacking),
    ),
    (
        "_kEAGLColorFormatRGBA8",
        HostConstant::NSString(kEAGLColorFormatRGBA8),
    ),
    (
        "_kEAGLColorFormatRGB565",
        HostConstant::NSString(kEAGLColorFormatRGB565),
    ),
];

type EAGLRenderingAPI = u32;
const kEAGLRenderingAPIOpenGLES1: EAGLRenderingAPI = 1;
#[allow(dead_code)]
const kEAGLRenderingAPIOpenGLES2: EAGLRenderingAPI = 2;
#[allow(dead_code)]
const kEAGLRenderingAPIOpenGLES3: EAGLRenderingAPI = 3;

// [2026-10-06 第十轮 R10-A2] 快路径的浮层画布纹理(建在游戏上下文里):(纹理名, 画布宽, 画布高, 是否叠加,
// 有内容的矩形 x0, y0, x1, y1 [GL 坐标,左闭右开])。
// 合成器在运行循环里只把「找全屏层时被跳过的小浮层」画进一张透明的整屏画布,读回变动区域交给这里上传
// (upload_fastpath_overlay_region);快路径出帧时在游戏画面之上半透明叠加这张纹理(draw_overlay_texture),
// 公告板正文、好友村搜索框等浮层照原版可见,又不必为它们退回每帧整屏回读的慢路径。
thread_local! {
    static OVERLAY_TEX: std::cell::Cell<(GLuint, u32, u32, bool, (u32, u32, u32, u32))> =
        const { std::cell::Cell::new((0, 0, 0, false, (0, 0, 0, 0))) };
}

pub(super) struct EAGLContextHostObject {
    pub(super) gles_ctx: Option<Box<dyn GLESContext>>,
    /// Mapping of OpenGL ES renderbuffer names to `EAGLDrawable` instances
    /// (always `CAEAGLLayer*`). Retains the instance so it won't dangle.
    renderbuffer_drawable_bindings: Rc<RefCell<HashMap<GLuint, id>>>,
    fps_counter: Option<FpsCounter>,
    next_frame_due: Option<Instant>,
    pub mapped_buffers: HashMap<GLuint, (MutPtr<GLvoid>, *mut GLvoid)>,
    present_texture: Option<PresentTexture>,
}
impl HostObject for EAGLContextHostObject {}

/// [2026-12-24 省电] 直接上屏时画到窗口上的那张纹理,尺寸不变就一直用同一张:原来每帧新建、删除一张整屏纹理,驱动每次都要
/// 重新分配、回收几兆显存。纹理名只在创建它的图形上下文里有效,所以跟着上下文存。
#[derive(Clone, Copy)]
struct PresentTexture {
    name: GLuint,
    width: GLsizei,
    height: GLsizei,
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation EAGLContext: NSObject

+ (id)alloc {
    let host_object = Box::new(EAGLContextHostObject {
        gles_ctx: None,
        renderbuffer_drawable_bindings: Rc::new(RefCell::new(HashMap::new())),
        fps_counter: None,
        next_frame_due: None,
        mapped_buffers: HashMap::new(),
        present_texture: None,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (id)currentContext {
    env.framework_state.opengles.current_ctx_for_thread(env.current_thread).unwrap_or(nil)
}
+ (bool)setCurrentContext:(id)context { // EAGLContext*
    super::gles_guest::on_guest_context_switch();
    retain(env, context);

    let current_ctx = env.framework_state.opengles.current_ctx_for_thread(env.current_thread);

    if let Some(old_ctx) = std::mem::take(current_ctx) {
        release(env, old_ctx);
    }

    // reborrow
    let current_ctx = env.framework_state.opengles.current_ctx_for_thread(env.current_thread);

    if context != nil {
        *current_ctx = Some(context);
    }

    true
}

- (id)initWithAPI:(EAGLRenderingAPI)api sharegroup:(id)group {
    if api != kEAGLRenderingAPIOpenGLES1 {
        log!(
            "TODO: App requested EAGL initWithAPI:{} sharegroup:{:?}, returning nil as we only support API 1 for now",
            api,
            group
        );
        return nil;
    }

    if group == nil {
        return msg![env; this initWithAPI:api];
    }

    let window = env.window.as_mut().expect("OpenGL ES is not supported in headless mode");
    let prev_context = env.objc.borrow_mut::<EAGLContextHostObject>(group).gles_ctx.as_mut().unwrap();

    // This is sort of a hack - we set the "current" context, then immediately
    // drop it. Since we know all the code between here and creating the new
    // context, we know that there won't be any context switches, so it's fine
    // to do this.
    {
        let _prev_ctx = prev_context.make_current(window);
    }
    env.window.as_mut().unwrap().set_share_with_current_context(true);

    let mut gles1_ins = create_gles1_ctx(env);

    let window = env.window.as_mut().expect("OpenGL ES is not supported in headless mode");
    {
        let gles1_ctx = gles1_ins.make_current(window);
        log!("Driver info: {}", unsafe { gles1_ctx.driver_description() });
    }

    env.objc.borrow_mut::<EAGLContextHostObject>(this).gles_ctx = Some(gles1_ins);

    env.window.as_mut().unwrap().set_share_with_current_context(false);

    env.objc.borrow_mut::<EAGLContextHostObject>(this).renderbuffer_drawable_bindings = env.objc.borrow::<EAGLContextHostObject>(group).renderbuffer_drawable_bindings.clone();
    this
}

- (id)initWithAPI:(EAGLRenderingAPI)api {
    if api != kEAGLRenderingAPIOpenGLES1 {
        log!(
            "TODO: App requested EAGL initWithAPI:{}, returning nil as we only support API 1 for now",
            api
        );
        return nil;
    }

    let mut gles1_ins = create_gles1_ctx(env);

    let window = env.window.as_mut().expect("OpenGL ES is not supported in headless mode");
    {
        let gles1_ctx = gles1_ins.make_current(window);
        log!("Driver info: {}", unsafe { gles1_ctx.driver_description() });
    }

    env.objc.borrow_mut::<EAGLContextHostObject>(this).gles_ctx = Some(gles1_ins);

    this
}

- (EAGLRenderingAPI)API {
    // TODO: support later API versions
    kEAGLRenderingAPIOpenGLES1
}

- (id)sharegroup {
    // We use object itself as the sharegroup.
    // Check initWithAPI:sharegroup: for more info
    this
}

- (())dealloc {
    let host_obj = env.objc.borrow_mut::<EAGLContextHostObject>(this);
    for &(guest_buf, _host_buf) in host_obj.mapped_buffers.values() {
        env.mem.free(guest_buf);
    }
    if Rc::strong_count(&host_obj.renderbuffer_drawable_bindings) == 1 {
        let bindings = std::mem::take(&mut host_obj.renderbuffer_drawable_bindings);
        for (_renderbuffer, drawable) in bindings.take() {
            release(env, drawable);
        }
    }
    env.objc.dealloc_object(this, &mut env.mem);
}

- (bool)renderbufferStorage:(NSUInteger)target
               fromDrawable:(id)drawable { // EAGLDrawable (always CAEAGLayer*)
    assert!(drawable != nil); // TODO: handle unbinding

    assert!(target == gles11::RENDERBUFFER_OES);

    let props: id = msg![env; drawable drawableProperties];

    let format_key = get_static_str(env, kEAGLDrawablePropertyColorFormat);
    let format_rgba8 = get_static_str(env, kEAGLColorFormatRGBA8);
    let format_rgb565 = get_static_str(env, kEAGLColorFormatRGB565);

    let format: id = msg![env; props objectForKey:format_key];
    // Theoretically this should map formats like:
    // - kColorFormatRGBA8 => RGBA8_OES
    // - kColorFormatRGB565 => RGB565_OES
    // However, the specification of EXT_framebuffer_object allows the
    // implementation to arbitrarily restrict which formats can be rendered to,
    // and it seems like RGB565 isn't supported, at least on a machine with
    // Intel HD Graphics 615 running macOS Monterey. I don't think RGBA8 is
    // guaranteed either, but it at least seems to work.
    if !msg![env; format isEqual:format_rgba8] && !msg![env; format isEqual:format_rgb565] {
        log!("[renderbufferStorage:{:?} fromDrawable:{:?}] Warning: unhandled format {:?}, using RGBA8", target, drawable, format);
    }
    let internalformat = gles11::RGBA8_OES;

    let (width, height) = {
        let bounds: CGRect = msg![env; drawable bounds];
        let CGSize { width, height } = bounds.size;
        assert!((0.0..(u32::MAX as f32)).contains(&width));
        assert!((0.0..(u32::MAX as f32)).contains(&height));
        let scale_hack = env.options.scale_hack.get();
        (width.round() as u32 * scale_hack, height.round() as u32 * scale_hack)
    };

    let window = env.window.as_mut().expect("OpenGL ES is not supported in headless mode");

    let renderbuffer = {
        // Unclear from documentation if this method requires an appropriate
        // context to already be active, but that seems to be the case
        // in practice?
        let mut gles = super::sync_context(&mut env.framework_state.opengles, &mut env.objc, window, env.current_thread);
        unsafe {
            gles.RenderbufferStorageOES(target, internalformat, width.try_into().unwrap(), height.try_into().unwrap());
            let mut renderbuffer = 0;
            gles.GetIntegerv(gles11::RENDERBUFFER_BINDING_OES, &mut renderbuffer);
            renderbuffer as _
        }
    };

    retain(env, drawable);
    let host_obj = env.objc.borrow_mut::<EAGLContextHostObject>(this);
    let maybe_old_drawable = host_obj.renderbuffer_drawable_bindings.borrow_mut().insert(
        renderbuffer,
        drawable
    );
    if let Some(old_drawable) = maybe_old_drawable {
        release(env, old_drawable);
    }

    true
}

- (bool)presentRenderbuffer:(NSUInteger)target {
    assert!(target == gles11::RENDERBUFFER_OES);

    // The presented frame should be displayed ASAP, but the next one must be
    // delayed, so this needs to be checked before returning.
    let sleep_for = limit_framerate(&mut env.objc.borrow_mut::<EAGLContextHostObject>(this).next_frame_due, &env.options);

    if env.options.print_fps {
        env
            .objc
            .borrow_mut::<EAGLContextHostObject>(this)
            .fps_counter
            .get_or_insert_with(FpsCounter::start)
            .count_frame(format_args!("EAGLContext {this:?}"));
    }

    let fullscreen = find_fullscreen_eagl_layer_and_rotation(env);
    let fullscreen_layer = fullscreen.map_or(nil, |(layer, _)| layer);

    // Unclear from documentation if this method requires the context to be
    // current, but it would be weird if it didn't?
    let window = env.window.as_mut().expect("OpenGL ES is not supported in headless mode");
    let mut gles = super::sync_context(&mut env.framework_state.opengles, &mut env.objc, window, env.current_thread);

    let renderbuffer: GLuint = unsafe {
        let mut renderbuffer = 0;
        gles.GetIntegerv(gles11::RENDERBUFFER_BINDING_OES, &mut renderbuffer);
        renderbuffer as _
    };

    std::mem::drop(gles);

    let Some(&drawable) = env
        .objc
        .borrow::<EAGLContextHostObject>(this)
        .renderbuffer_drawable_bindings
        .borrow()
        .get(&renderbuffer) else {
        log_dbg!("Can't present a renderbuffer {:?} not bound to a drawable!", renderbuffer);
        return false;
    };

    // We're presenting to the opaque CAEAGLLayer that covers the screen.
    // We can use the fast path where we skip composition and present directly.
    if let Some((_, layer_rotation)) = fullscreen.filter(|&(layer, _)| layer == drawable) {
        log_dbg!(
            "Layer {:?} is the fullscreen layer, presenting renderbuffer {:?} directly (fast path).",
            drawable,
            renderbuffer,
        );
        // re-borrow
        unsafe {
            present_renderbuffer(env, layer_rotation);
        }
        env.framework_state.opengles.direct_frame = Some((renderbuffer, drawable));
    } else {
        if fullscreen_layer != nil {
            // If there's a single layer that covers the screen, and this isn't
            // it, there's no point in presenting the output because it won't be
            // seen. Using a noisy log because it's a weird scenario and might
            // indicate a bug.
            log!(
                "Layer {:?} is not the fullscreen layer {:?}, skipping presentation of renderbuffer {:?}!",
                drawable,
                fullscreen_layer,
                renderbuffer,
            );
            if let Some(sleep_for) = sleep_for {
                env.sleep(sleep_for);
            }
            return true;
        }

        // The very slow and inefficient path: not only does glReadPixels()
        // block the thread until rendering finishes, but the result has to be
        // copied back to system RAM, and then will have to be copied to VRAM
        // again during composition. find_fullscreen_eagl_layer() exists to
        // avoid this.
        log_dbg!(
            "There is no fullscreen layer, presenting renderbuffer {:?} to layer {:?} by copying to RAM (slow path).",
            renderbuffer,
            drawable,
        );
        let pixels_vec = get_pixels_vec_for_presenting(env, drawable);
        // re-borrow
        let (pixels_vec, width, height) = {
            let mut gles = super::sync_context(&mut env.framework_state.opengles, &mut env.objc, env.window.as_mut().unwrap(), env.current_thread);
            unsafe {
                read_renderbuffer(gles.as_mut(), pixels_vec)
            }
        };
        present_pixels(env, drawable, pixels_vec, width, height);
        env.framework_state.opengles.direct_frame = None;
    }
    log_frame_rate(drawable == fullscreen_layer);

    if let Some(sleep_for) = sleep_for {
        env.sleep(sleep_for);
    }

    true
}

@end

};

/// Implement framerate limiting.
///
/// The real iPhone OS seems to force 60Hz v-sync in `presentRenderbuffer:`.
/// touchHLE does not force v-sync, and its users might not have 60Hz monitors
/// in any case, so to avoid excessive FPS or games running too fast, we need
/// to simulate it.
///
/// V-sync is essentially a limiter with no "slop", or allowance for frames
/// arriving late: if the frame misses a 60Hz interval, it must wait until the
/// next one. This is quite harsh: if frames consistently arrive very slightly
/// late, the framerate is halved!
///
/// Most games already use NSTimer, which is itself a v-sync-like limiter.
/// For the remainder, let's do something a bit kinder, for the benefit of users
/// with slow systems or which are using high scale hack settings: allow at most
/// an interval's worth of accumulated slop. Allowing infinite accumulation of
/// slop is not desirable, because if the game is running slowly for a long time
/// and suddenly speeds back up, it will then run too fast for a long time.
fn limit_framerate(next_frame_due: &mut Option<Instant>, options: &Options) -> Option<Duration> {
    let interval = {
        let fps = options.fps_limit?;
        1.0 / fps
    };
    let interval_rust = Duration::from_secs_f64(interval);

    let &mut Some(current_frame_due) = next_frame_due else {
        // First frame presented: no delay yet.
        *next_frame_due = Some(Instant::now() + interval_rust);
        return None;
    };

    let now = Instant::now();
    *next_frame_due = if now > current_frame_due + interval_rust {
        // Too much slop has accumulated. Make the next frame wait for the next
        // interval.
        log_dbg!("Too much slop accumulated, skipping an interval.");
        Some(
            current_frame_due
                + Duration::from_secs_f64(
                    interval * (((now - current_frame_due).as_secs_f64() / interval).ceil()),
                ),
        )
    } else {
        // Time next frame based on when the current frame was due, not
        // the current time, so as to allow some slop.
        Some(current_frame_due + interval_rust)
    };

    if now < current_frame_due {
        // Frame was presented early, delay it to maintain framerate limit.
        Some(current_frame_due.saturating_duration_since(now))
    } else {
        // Frame was presented on time or late, don't delay.
        None
    }
}

// These helper functions make the state backup code easier to read, but
// more importantly, they make it free of mutable variables that wouldn't
// get caught by Rust's unused variable warnings, which are useful to check
// we actually restore the stuff we back up.

unsafe fn get_ptr(gles: &mut dyn GLES, pname: GLenum) -> *const GLvoid {
    let mut ptr = std::ptr::null();
    gles.GetPointerv(pname, &mut ptr);
    ptr
}
// Safety: caller's responsibility to use appropriate N.
unsafe fn get_ints<const N: usize>(gles: &mut dyn GLES, pname: GLenum) -> [GLint; N] {
    let mut res = [0; N];
    gles.GetIntegerv(pname, res.as_mut_ptr());
    res
}
// Safety: caller's responsibility to only use this for scalars.
unsafe fn get_int(gles: &mut dyn GLES, pname: GLenum) -> GLint {
    get_ints::<1>(gles, pname)[0]
}
// Safety: caller's responsibility to use appropriate N.
unsafe fn get_tex_env_ints<const N: usize>(
    gles: &mut dyn GLES,
    target: GLenum,
    pname: GLenum,
) -> [GLint; N] {
    let mut res = [0; N];
    gles.GetTexEnviv(target, pname, res.as_mut_ptr());
    res
}
// Safety: caller's responsibility to only use this for scalars.
unsafe fn get_tex_env_int(gles: &mut dyn GLES, target: GLenum, pname: GLenum) -> GLint {
    get_tex_env_ints::<1>(gles, target, pname)[0]
}
// Safety: caller's responsibility to use appropriate N.
unsafe fn get_floats<const N: usize>(gles: &mut dyn GLES, pname: GLenum) -> [GLfloat; N] {
    let mut res = [0.0; N];
    gles.GetFloatv(pname, res.as_mut_ptr());
    res
}
unsafe fn get_renderbuffer_size(gles: &mut dyn GLES) -> (GLsizei, GLsizei) {
    let mut width: GLint = 0;
    let mut height: GLint = 0;
    gles.GetRenderbufferParameterivOES(
        gles11::RENDERBUFFER_OES,
        gles11::RENDERBUFFER_WIDTH_OES,
        &mut width,
    );
    gles.GetRenderbufferParameterivOES(
        gles11::RENDERBUFFER_OES,
        gles11::RENDERBUFFER_HEIGHT_OES,
        &mut height,
    );
    (width, height)
}

/// Copies the pixels in a renderbuffer bound to `GL_RENDERBUFFER_BINDING_OES`
/// (which should be provided by the app) to a provided [Vec], trying to avoid
/// noticeably modifying OpenGL ES state while doing so.
///
/// This uses `glReadPixels()`, with all the associated performance risks. Any
/// existing content in the [Vec] will bereplaced. The format is RGBA8.
/// The returned values are the [Vec], the width and height.
///
/// The provided context must be current.
unsafe fn read_renderbuffer(gles: &mut dyn GLES, mut pixel_buffer: Vec<u8>) -> (Vec<u8>, u32, u32) {
    let renderbuffer: GLuint = get_int(gles, gles11::RENDERBUFFER_BINDING_OES) as _;
    let (width, height) = get_renderbuffer_size(gles);
    let width_u32: u32 = width.try_into().unwrap();
    let height_u32: u32 = height.try_into().unwrap();

    // To avoid confusing the guest app, we need to be able to undo any
    // state changes we make.
    let old_framebuffer: GLuint = get_int(gles, gles11::FRAMEBUFFER_BINDING_OES) as _;

    // Create a framebuffer we can use to read from the renderbuffer
    let mut src_framebuffer = 0;
    gles.GenFramebuffersOES(1, &mut src_framebuffer);
    gles.BindFramebufferOES(gles11::FRAMEBUFFER_OES, src_framebuffer);
    gles.FramebufferRenderbufferOES(
        gles11::FRAMEBUFFER_OES,
        gles11::COLOR_ATTACHMENT0_OES,
        gles11::RENDERBUFFER_OES,
        renderbuffer,
    );

    // Read the pixels
    let size = (width_u32 as usize)
        .checked_mul(height_u32 as usize)
        .unwrap()
        .checked_mul(4)
        .unwrap();
    pixel_buffer.clear();
    pixel_buffer.reserve_exact(size);
    let before = Instant::now();
    gles.ReadPixels(
        0,
        0,
        width,
        height,
        gles11::RGBA,
        gles11::UNSIGNED_BYTE,
        pixel_buffer.as_mut_ptr() as *mut _,
    );
    log_dbg!(
        "glReadPixels(0, 0, {}, {}, …) took {:?}",
        width,
        height,
        Instant::now().saturating_duration_since(before)
    );
    pixel_buffer.set_len(size);

    // Clean up the framebuffer object since we no longer need it.
    gles.DeleteFramebuffersOES(1, &src_framebuffer);

    // Restore the framebuffer binding
    gles.BindFramebufferOES(gles11::FRAMEBUFFER_OES, old_framebuffer);

    (pixel_buffer, width_u32, height_u32)
}

/// Copies the pixels in a renderbuffer bound to `GL_RENDERBUFFER_BINDING_OES`
/// (which should be provided by the app) to a texture and presents it with
/// [present_frame], trying to avoid noticeably modifying OpenGL ES state while
/// doing so. The front and back buffers are then swapped.
unsafe fn present_renderbuffer(env: &mut Environment, layer_rotation: Matrix<2>) {
    // Save these for when we need to draw the frame
    let viewport = env.window.as_mut().unwrap().viewport();
    // [MoleWorld 智能分辨率] 完整 drawable 尺寸,供 present_frame 的 --ambient-fill 环境补边。
    let full_size = env.window.as_ref().unwrap().drawable_size();
    // 图层自身的旋转与窗口方向的旋转相乘:横屏游戏两者正好抵消。只用窗口方向的话画面会侧倒。
    let rotation_matrix = {
        let window_rotation = env.window.as_mut().unwrap().rotation_matrix();
        let [[a, b], [c, d]] = *layer_rotation.multiply(&window_rotation).columns();
        Matrix::<2>::from_columns([[a.round(), b.round()], [c.round(), d.round()]])
    };
    // [2026-10-06 第十轮 R10-A2] 合成器备好了浮层画布、且这次找全屏层时确实跳过了浮层,就叠加上去
    // (浮层画布是竖屏画布,用窗口方向的旋转)。浮层刚消失时 skipped_overlays 已为空,不会叠出残影。
    let overlay = {
        let (texture, canvas_w, canvas_h, active, content) = OVERLAY_TEX.with(|c| c.get());
        if active
            && texture != 0
            && !crate::frameworks::core_animation::ca_eagl_layer::skipped_overlays().is_empty()
        {
            Some(FastpathOverlay {
                texture,
                canvas: (canvas_w, canvas_h),
                content,
                rotation_matrix: env.window.as_mut().unwrap().rotation_matrix(),
            })
        } else {
            None
        }
    };
    let virtual_cursor_visible_at = env.window.as_mut().unwrap().virtual_cursor_visible_at();
    // [MoleWorld iOS] 窗口真实默认 framebuffer(桌面/安卓=0),传给 present_frame 绑定。
    let window_default_fbo = env.window.as_ref().unwrap().default_framebuffer();

    let context = env
        .framework_state
        .opengles
        .current_ctx_for_thread(env.current_thread)
        .unwrap();
    let old_texture = env
        .objc
        .borrow::<EAGLContextHostObject>(context)
        .present_texture;

    let gles_ctx = super::get_thread_context(
        &mut env.framework_state.opengles,
        &mut env.objc,
        env.current_thread,
    );

    let mut gles_boxed = gles_ctx.make_current(env.window.as_mut().unwrap());
    let gles = gles_boxed.as_mut();

    // We can't directly copy the content of the renderbuffer to the default
    // framebuffer (the window), but if we attach it to a framebuffer object, we
    // can use glCopyTexSubImage2D() to copy it to a texture, which we can then
    // draw to the default framebuffer via a textured quad, which can be
    // rotated, scaled or letterboxed as appropriate.

    let renderbuffer: GLuint = get_int(gles, gles11::RENDERBUFFER_BINDING_OES) as _;
    let (width, height) = get_renderbuffer_size(gles);

    // To avoid confusing the guest app, we need to be able to undo any
    // state changes we make.
    let old_framebuffer: GLuint = get_int(gles, gles11::FRAMEBUFFER_BINDING_OES) as _;
    let old_texture_2d: GLuint = get_int(gles, gles11::TEXTURE_BINDING_2D) as _;

    // Create a framebuffer we can use to read from the renderbuffer
    let mut src_framebuffer = 0;
    gles.GenFramebuffersOES(1, &mut src_framebuffer);
    gles.BindFramebufferOES(gles11::FRAMEBUFFER_OES, src_framebuffer);
    gles.FramebufferRenderbufferOES(
        gles11::FRAMEBUFFER_OES,
        gles11::COLOR_ATTACHMENT0_OES,
        gles11::RENDERBUFFER_OES,
        renderbuffer,
    );

    // Copy the pixels in the framebuffer to the texture
    // 尺寸没变、纹理也还在才接着用。万一被删掉了就重建,否则会一直黑到下次改尺寸。
    let reusable = old_texture.filter(|t| {
        (t.width, t.height) == (width, height) && gles.IsTexture(t.name) == gles11::TRUE
    });
    let texture = if let Some(texture) = reusable {
        gles.BindTexture(gles11::TEXTURE_2D, texture.name);
        gles.CopyTexSubImage2D(gles11::TEXTURE_2D, 0, 0, 0, 0, 0, width, height);
        texture
    } else {
        if let Some(old_texture) = old_texture {
            gles.DeleteTextures(1, &old_texture.name);
        }
        let mut name: GLuint = 0;
        gles.GenTextures(1, &mut name);
        gles.BindTexture(gles11::TEXTURE_2D, name);
        gles.CopyTexImage2D(
            gles11::TEXTURE_2D,
            0,
            gles11::RGB as _,
            0,
            0,
            width,
            height,
            0,
        );
        // The texture will not have any mip levels so we must ensure the filter
        // does not use them, else rendering will fail.
        gles.TexParameteri(
            gles11::TEXTURE_2D,
            gles11::TEXTURE_MIN_FILTER,
            gles11::LINEAR as _,
        );
        PresentTexture {
            name,
            width,
            height,
        }
    };
    // 不带旋转时坐标都在 0~1,夹住边缘;带旋转时坐标会越界,必须重复(见 present_frame)。窗口会转,每帧按当时的设。
    #[cfg(not(target_os = "ios"))]
    {
        let wrap = if rotation_matrix == Matrix::<2>::identity() {
            gles11::CLAMP_TO_EDGE
        } else {
            gles11::REPEAT
        };
        gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_WRAP_S, wrap as _);
        gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_WRAP_T, wrap as _);
    }
    // [MoleWorld iOS 黑屏根治] 这条是【游戏真机主呈现路径】(EAGL fast path):把屏幕大小
    // 的游戏 renderbuffer CopyTexImage2D 成一张纹理再画到屏幕。该纹理是 NPOT(960×640/
    // 1024×768/自适配尺寸),原版只设了 MIN_FILTER、wrap 停在默认 GL_REPEAT。桌面 GL2.1
    // (gles1_on_gl2)容忍 NPOT+REPEAT 故 Mac 一直正常;但【原生 iOS GLES1.1】对 NPOT 纹理
    // 仅在 CLAMP_TO_EDGE+非 mipmap 过滤时才【完整】,否则纹理 texture-incomplete:即便
    // GL_TEXTURE_2D 已 Enable、TEXTURE_BINDING_2D 非 0,采样也按『纹理被禁用』处理且【不报
    // glError】→ REPLACE 环境下整块四边形纯黑。这正是真机『纹理有内容(读回非0)却 present 全黑、
    // 纯色四边形却正常、glErr=0』的根因。composition.rs / window.rs(splash)早已为各自的 NPOT
    // 纹理补了 CLAMP_TO_EDGE,唯独这条游戏主路径漏补。仅 iOS 加,Mac 保持 REPEAT 不回归。
    #[cfg(target_os = "ios")]
    {
        gles.TexParameteri(
            gles11::TEXTURE_2D,
            gles11::TEXTURE_MAG_FILTER,
            gles11::LINEAR as _,
        );
        gles.TexParameteri(
            gles11::TEXTURE_2D,
            gles11::TEXTURE_WRAP_S,
            gles11::CLAMP_TO_EDGE as _,
        );
        gles.TexParameteri(
            gles11::TEXTURE_2D,
            gles11::TEXTURE_WRAP_T,
            gles11::CLAMP_TO_EDGE as _,
        );
    }

    // Clean up the framebuffer object since we no longer need it.
    // This also sets the framebuffer bindings back to zero, so rendering
    // will go to the default framebuffer (the window).
    gles.DeleteFramebuffersOES(1, &src_framebuffer);

    // Reset various things that could affect the quad or virtual cursor we're
    // going to draw. Back up the old state while doing so, so it can be
    // restored later. The app's subsequent drawing will be messed up if we
    // don't restore it.
    // 只对明确处于关闭状态的开关省去重复操作。若驱动未写回查询
    // （例如不支持扩展），仍按原先的路径在绘制前后各关闭一次。
    const UNKNOWN: GLboolean = GLboolean::MAX;
    let old_arrays = {
        let mut old_arrays = [UNKNOWN; gles1_on_gl2::ARRAYS.len()];
        for (is_enabled, info) in old_arrays.iter_mut().zip(gles1_on_gl2::ARRAYS.iter()) {
            gles.GetBooleanv(info.name, is_enabled);
            if *is_enabled != gles11::FALSE {
                gles.DisableClientState(info.name);
            }
        }
        old_arrays
    };
    let old_capabilities = {
        let mut old_capabilities = [UNKNOWN; gles1_on_gl2::CAPABILITIES.len()];
        for (is_enabled, &name) in old_capabilities
            .iter_mut()
            .zip(gles1_on_gl2::CAPABILITIES.iter())
        {
            gles.GetBooleanv(name, is_enabled);
            if *is_enabled != gles11::FALSE {
                gles.Disable(name);
            }
        }
        old_capabilities
    };
    let old_matrix_mode: GLenum = get_int(gles, gles11::MATRIX_MODE) as _;
    for mode in [gles11::MODELVIEW, gles11::PROJECTION, gles11::TEXTURE] {
        gles.MatrixMode(mode);
        gles.PushMatrix();
        gles.LoadIdentity();
    }
    let old_color: [GLfloat; 4] = get_floats(gles, gles11::CURRENT_COLOR);
    gles.Color4f(1.0, 1.0, 1.0, 1.0);

    // Back up other things that will be modified while drawing.
    let old_viewport: (GLint, GLint, GLsizei, GLsizei) = {
        let [x, y, width, height] = get_ints(gles, gles11::VIEWPORT);
        (x, y, width as _, height as _)
    };
    let old_clear_color: [GLfloat; 4] = get_floats(gles, gles11::COLOR_CLEAR_VALUE);
    let old_array_buffer: GLuint = get_int(gles, gles11::ARRAY_BUFFER_BINDING) as _;
    let old_vertex_array_binding: GLuint = get_int(gles, gles11::VERTEX_ARRAY_BUFFER_BINDING) as _;
    let old_vertex_array_size: GLint = get_int(gles, gles11::VERTEX_ARRAY_SIZE);
    let old_vertex_array_type: GLenum = get_int(gles, gles11::VERTEX_ARRAY_TYPE) as _;
    let old_vertex_array_stride: GLsizei = get_int(gles, gles11::VERTEX_ARRAY_STRIDE) as _;
    let old_vertex_array_pointer = get_ptr(gles, gles11::VERTEX_ARRAY_POINTER);
    let old_tex_coord_array_binding: GLuint =
        get_int(gles, gles11::TEXTURE_COORD_ARRAY_BUFFER_BINDING) as _;
    let old_tex_coord_array_size: GLint = get_int(gles, gles11::TEXTURE_COORD_ARRAY_SIZE);
    let old_tex_coord_array_type: GLenum = get_int(gles, gles11::TEXTURE_COORD_ARRAY_TYPE) as _;
    let old_tex_coord_array_stride: GLsizei =
        get_int(gles, gles11::TEXTURE_COORD_ARRAY_STRIDE) as _;
    let old_tex_coord_array_pointer = get_ptr(gles, gles11::TEXTURE_COORD_ARRAY_POINTER);
    let old_blend_sfactor: GLenum = get_int(gles, gles11::BLEND_SRC) as _;
    let old_blend_dfactor: GLenum = get_int(gles, gles11::BLEND_DST) as _;

    let old_tex_env_mode = get_tex_env_int(gles, gles11::TEXTURE_ENV, gles11::TEXTURE_ENV_MODE);
    // if the mode is REPLACE, we don't have to reset the other texture
    // environment values
    let tex_env_mode_arr = [gles11::REPLACE; 1];
    gles.TexEnviv(
        gles11::TEXTURE_ENV,
        gles11::TEXTURE_ENV_MODE,
        tex_env_mode_arr.as_ptr().cast(),
    );

    // Draw the quad
    log_once!("[appframe] 首次 EAGL present_renderbuffer → present_frame(app 自身渲染首帧;已绑默认 VAO 的 EAGL 上下文)");
    present_frame(gles, viewport, full_size, rotation_matrix, virtual_cursor_visible_at, window_default_fbo);
    if let Some(overlay) = overlay {
        draw_overlay_texture(gles, viewport, overlay);
        let dumped = if crate::window::test_canvas_active() {
            (0, 0, full_size.0, full_size.1)
        } else {
            viewport
        };
        crate::mole_diag::dump_frame_again(gles, dumped);
    }

    // 上屏、虚拟光标和叠加层只可能开启以下两种数组及两种能力。
    // 原来已开启的逐个恢复，其余仅复位可能被改动的开关。
    for (&is_enabled, info) in old_arrays.iter().zip(gles1_on_gl2::ARRAYS.iter()) {
        match is_enabled {
            gles11::TRUE => gles.EnableClientState(info.name),
            gles11::FALSE if !matches!(info.name, gles11::VERTEX_ARRAY | gles11::TEXTURE_COORD_ARRAY) => {}
            _ => gles.DisableClientState(info.name),
        }
    }
    for (&is_enabled, &name) in old_capabilities
        .iter()
        .zip(gles1_on_gl2::CAPABILITIES.iter())
    {
        match is_enabled {
            gles11::TRUE => gles.Enable(name),
            gles11::FALSE if !matches!(name, gles11::TEXTURE_2D | gles11::BLEND) => {}
            _ => gles.Disable(name),
        }
    }
    for mode in [gles11::MODELVIEW, gles11::PROJECTION, gles11::TEXTURE] {
        gles.MatrixMode(mode);
        gles.PopMatrix();
    }
    gles.MatrixMode(old_matrix_mode);
    gles.Color4f(old_color[0], old_color[1], old_color[2], old_color[3]);
    gles.Viewport(
        old_viewport.0,
        old_viewport.1,
        old_viewport.2,
        old_viewport.3,
    );
    gles.ClearColor(
        old_clear_color[0],
        old_clear_color[1],
        old_clear_color[2],
        old_clear_color[3],
    );
    // GL_ARRAY_BUFFER is implicitly used by the Pointer functions but is also
    // an independent binding.
    gles.BindBuffer(gles11::ARRAY_BUFFER, old_vertex_array_binding);
    gles.VertexPointer(
        old_vertex_array_size,
        old_vertex_array_type,
        old_vertex_array_stride,
        old_vertex_array_pointer,
    );
    gles.BindBuffer(gles11::ARRAY_BUFFER, old_tex_coord_array_binding);
    gles.TexCoordPointer(
        old_tex_coord_array_size,
        old_tex_coord_array_type,
        old_tex_coord_array_stride,
        old_tex_coord_array_pointer,
    );
    gles.BindBuffer(gles11::ARRAY_BUFFER, old_array_buffer);
    gles.BlendFunc(old_blend_sfactor, old_blend_dfactor);

    let old_tex_env_mode_arr = [old_tex_env_mode; 1];
    gles.TexEnviv(
        gles11::TEXTURE_ENV,
        gles11::TEXTURE_ENV_MODE,
        old_tex_env_mode_arr.as_ptr().cast(),
    );

    std::mem::drop(gles_boxed);

    // SDL2's documentation warns 0 should be bound to the draw framebuffer
    // when swapping the window, so this is the perfect moment.
    env.window.as_ref().unwrap().swap_window();

    let mut gles_boxed = gles_ctx.make_current(env.window.as_mut().unwrap());
    let gles = gles_boxed.as_mut();

    // Restore the other bindings
    gles.BindTexture(gles11::TEXTURE_2D, old_texture_2d);
    gles.BindFramebufferOES(gles11::FRAMEBUFFER_OES, old_framebuffer);

    // { let err = gles.GetError(); if err != 0 { panic!("{:#x}", err); } }

    std::mem::drop(gles_boxed);
    env.objc
        .borrow_mut::<EAGLContextHostObject>(context)
        .present_texture = Some(texture);
}

/// [2026-10-06 第十轮 R10-A2] 快路径要叠加的浮层:浮层画布纹理、画布尺寸、有内容的矩形(GL 坐标 x0, y0, x1, y1)、
/// 画布的旋转(浮层画布与合成画布同为竖屏画布,用窗口方向的旋转;游戏帧本身是横屏不旋转)。
#[derive(Clone, Copy)]
struct FastpathOverlay {
    texture: GLuint,
    canvas: (u32, u32),
    content: (u32, u32, u32, u32),
    rotation_matrix: Matrix<2>,
}

/// [2026-10-06 第十轮 R10-A2] 在 present_frame 画好的画面上,用预乘 alpha 混合(与合成器一致:ONE, ONE_MINUS_SRC_ALPHA)
/// 叠加浮层画布。只画有内容的那块矩形,不画整屏:模拟器的 GLES 是软件光栅化,每帧多一个整屏混合四边形
/// 实测好友村帧率从 24.5 掉到 14.5。映射与 present_frame 一致:顶点 v 对应纹理坐标 R·(v/2)+0.5(绕中心旋转),
/// 所以纹理坐标 tc 处的顶点是 v = 2·R⁻¹·(tc−0.5)。不清屏。只在 present_renderbuffer 存还状态的区间里调用。
unsafe fn draw_overlay_texture(
    gles: &mut dyn GLES,
    viewport: (u32, u32, u32, u32),
    overlay: FastpathOverlay,
) {
    let FastpathOverlay {
        texture,
        canvas: (canvas_w, canvas_h),
        content: (x0, y0, x1, y1),
        rotation_matrix,
    } = overlay;
    if x1 <= x0 || y1 <= y0 || canvas_w == 0 || canvas_h == 0 {
        return;
    }
    let Some(inverse) = rotation_matrix.inverse() else {
        return;
    };
    if gles.IsTexture(texture) != gles11::TRUE {
        return;
    }
    gles.Viewport(viewport.0 as _, viewport.1 as _, viewport.2 as _, viewport.3 as _);
    gles.BindBuffer(gles11::ARRAY_BUFFER, 0);
    gles.ActiveTexture(gles11::TEXTURE0);
    gles.ClientActiveTexture(gles11::TEXTURE0);
    let (s0, s1) = (x0 as f32 / canvas_w as f32, x1 as f32 / canvas_w as f32);
    let (t0, t1) = (y0 as f32 / canvas_h as f32, y1 as f32 / canvas_h as f32);
    let tex_coords: [f32; 12] = [s0, t0, s0, t1, s1, t0, s1, t0, s0, t1, s1, t1];
    let mut vertices = [0f32; 12];
    let mut i = 0;
    while i < tex_coords.len() {
        let [x, y] = inverse.transform([tex_coords[i] - 0.5, tex_coords[i + 1] - 0.5]);
        vertices[i] = 2.0 * x;
        vertices[i + 1] = 2.0 * y;
        i += 2;
    }
    gles.MatrixMode(gles11::TEXTURE);
    gles.LoadIdentity();
    gles.EnableClientState(gles11::VERTEX_ARRAY);
    gles.VertexPointer(2, gles11::FLOAT, 0, vertices.as_ptr() as *const GLvoid);
    gles.EnableClientState(gles11::TEXTURE_COORD_ARRAY);
    gles.TexCoordPointer(2, gles11::FLOAT, 0, tex_coords.as_ptr() as *const GLvoid);
    gles.BindTexture(gles11::TEXTURE_2D, texture);
    gles.Enable(gles11::TEXTURE_2D);
    gles.Color4f(1.0, 1.0, 1.0, 1.0);
    gles.Enable(gles11::BLEND);
    gles.BlendFunc(gles11::ONE, gles11::ONE_MINUS_SRC_ALPHA);
    gles.DrawArrays(gles11::TRIANGLES, 0, 6);
    gles.Disable(gles11::BLEND);
}

/// [2026-10-06 第十轮 R10-A2] 快路径下没有要叠加的浮层(浮层消失、改走完整合成等):停止叠加。纹理留着复用。
pub(crate) fn set_fastpath_overlay_inactive() {
    OVERLAY_TEX.with(|c| {
        let (texture, width, height, _, content) = c.get();
        c.set((texture, width, height, false, content));
    });
}

/// [2026-10-06 第十轮 R10-A2] 由合成器在运行循环里调用(不在游戏 drawScene 帧栈上,不发任何消息):在游戏上下文里
/// 把浮层画布的一块区域(GL 行序,自下而上;region = x, y, 宽, 高)写进浮层纹理,并标记快路径要不要叠加它。
/// 纹理不存在或画布尺寸变了就新建一张全透明的(区域以外本来就是透明的,不必整张重传)。
/// 结束时游戏上下文保持为当前上下文,SDL 随之把游戏视图挂回窗口(合成时切到内部上下文挂上的是内部视图)。
/// 返回 false = 当前线程没有游戏上下文。
pub(crate) unsafe fn upload_fastpath_overlay_region(
    env: &mut Environment,
    canvas: (u32, u32),
    upload: Option<((u32, u32, u32, u32), &[u8])>,
    content: (u32, u32, u32, u32),
    active: bool,
) -> bool {
    if env
        .framework_state
        .opengles
        .current_ctx_for_thread(env.current_thread)
        .is_none()
    {
        return false;
    }
    let gles_ctx = super::get_thread_context(
        &mut env.framework_state.opengles,
        &mut env.objc,
        env.current_thread,
    );
    let mut gles_boxed = gles_ctx.make_current(env.window.as_mut().unwrap());
    let gles = gles_boxed.as_mut();
    let (mut texture, cached_w, cached_h, _, _) = OVERLAY_TEX.with(|c| c.get());
    if let Some(((x, y, width, height), pixels)) = upload {
        let old_texture_2d: GLuint = get_int(gles, gles11::TEXTURE_BINDING_2D) as _;
        let old_unpack_alignment: GLint = get_int(gles, gles11::UNPACK_ALIGNMENT);
        gles.PixelStorei(gles11::UNPACK_ALIGNMENT, 4);
        let reusable = texture != 0
            && cached_w == canvas.0
            && cached_h == canvas.1
            && gles.IsTexture(texture) == gles11::TRUE;
        if reusable {
            gles.BindTexture(gles11::TEXTURE_2D, texture);
        } else {
            if texture != 0 && gles.IsTexture(texture) == gles11::TRUE {
                gles.DeleteTextures(1, &texture);
            }
            texture = 0;
            gles.GenTextures(1, &mut texture);
            gles.BindTexture(gles11::TEXTURE_2D, texture);
            let zeros = vec![0u8; (canvas.0 * canvas.1 * 4) as usize];
            gles.TexImage2D(
                gles11::TEXTURE_2D,
                0,
                gles11::RGBA as _,
                canvas.0 as _,
                canvas.1 as _,
                0,
                gles11::RGBA,
                gles11::UNSIGNED_BYTE,
                zeros.as_ptr() as *const _,
            );
            // NPOT 画布:iOS 原生 GLES1 只有 CLAMP_TO_EDGE + 非 mipmap 过滤时才完整,否则采样成纯白。
            gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_MIN_FILTER, gles11::LINEAR as _);
            gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_MAG_FILTER, gles11::LINEAR as _);
            gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_WRAP_S, gles11::CLAMP_TO_EDGE as _);
            gles.TexParameteri(gles11::TEXTURE_2D, gles11::TEXTURE_WRAP_T, gles11::CLAMP_TO_EDGE as _);
        }
        if width > 0 && height > 0 {
            gles.TexSubImage2D(
                gles11::TEXTURE_2D,
                0,
                x as _,
                y as _,
                width as _,
                height as _,
                gles11::RGBA,
                gles11::UNSIGNED_BYTE,
                pixels.as_ptr() as *const _,
            );
        }
        gles.PixelStorei(gles11::UNPACK_ALIGNMENT, old_unpack_alignment);
        gles.BindTexture(gles11::TEXTURE_2D, old_texture_2d);
        OVERLAY_TEX.with(|c| c.set((texture, canvas.0, canvas.1, active, content)));
    } else {
        OVERLAY_TEX.with(|c| c.set((texture, cached_w, cached_h, active, content)));
    }
    log_once!("[合成] 直接上屏时叠加小浮层(公告板正文、搜索框等)");
    true
}

/// 合成器要重新出画面(弹窗、输入框盖上来)而上一帧是直接上屏的:图层里没有那一帧的像素,先从游戏的渲染缓冲
/// 补读一份,否则底下会闪一帧旧画面或黑屏。运行循环里合成排在游戏画下一帧之前,渲染缓冲里正是屏幕上那一帧。
pub fn refresh_direct_frame(env: &mut Environment) {
    let Some((renderbuffer, layer)) = env.framework_state.opengles.direct_frame.take() else {
        return;
    };
    let Some(context) = *env
        .framework_state
        .opengles
        .current_ctx_for_thread(env.current_thread)
    else {
        return;
    };
    let still_bound = env
        .objc
        .borrow::<EAGLContextHostObject>(context)
        .renderbuffer_drawable_bindings
        .borrow()
        .get(&renderbuffer)
        == Some(&layer);
    if !still_bound {
        return;
    }
    let pixels_vec = get_pixels_vec_for_presenting(env, layer);
    let (pixels_vec, width, height) = {
        let mut gles = super::sync_context(
            &mut env.framework_state.opengles,
            &mut env.objc,
            env.window.as_mut().unwrap(),
            env.current_thread,
        );
        unsafe {
            let old: GLuint = get_int(gles.as_mut(), gles11::RENDERBUFFER_BINDING_OES) as _;
            gles.BindRenderbufferOES(gles11::RENDERBUFFER_OES, renderbuffer);
            let result = read_renderbuffer(gles.as_mut(), pixels_vec);
            gles.BindRenderbufferOES(gles11::RENDERBUFFER_OES, old);
            result
        }
    };
    present_pixels(env, layer, pixels_vec, width, height);
}

/// 每分钟往日志里记一次平均帧率和走了哪条路,玩家反馈「卡」时日志里才有数字可看。
fn log_frame_rate(direct: bool) {
    use std::cell::Cell;
    thread_local! {
        /// (起点, 上一帧, 直接上屏帧数, 经合成器帧数)
        static STATS: Cell<Option<(Instant, Instant, u32, u32)>> = const { Cell::new(None) };
    }
    let now = Instant::now();
    // 隔了 5 秒以上没有新帧(切过后台)就重新计。
    let (start, _, mut directs, mut composed) = STATS
        .with(|s| s.get())
        .filter(|&(_, last, ..)| now.duration_since(last) < Duration::from_secs(5))
        .unwrap_or((now, now, 0, 0));
    if direct {
        directs += 1;
    } else {
        composed += 1;
    }
    let seconds = now.duration_since(start).as_secs_f32();
    if seconds < 60.0 {
        STATS.with(|s| s.set(Some((start, now, directs, composed))));
        return;
    }
    log!(
        "[帧率] 最近 {:.0} 秒平均 {:.1} 帧/秒(直接上屏 {} 帧,经合成器 {} 帧)",
        seconds,
        (directs + composed) as f32 / seconds,
        directs,
        composed
    );
    STATS.with(|s| s.set(Some((now, now, 0, 0))));
}
