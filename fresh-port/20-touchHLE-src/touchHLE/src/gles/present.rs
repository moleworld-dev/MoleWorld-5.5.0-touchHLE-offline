/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Utilities for presenting frames to the window using an abstract OpenGL ES
//! implementation.

use super::gles11_raw as gles11; // constants and types only
use super::GLES;
use crate::matrix::Matrix;
use std::time::{Duration, Instant};

pub struct FpsCounter {
    time: std::time::Instant,
    frames: u32,
}
impl FpsCounter {
    pub fn start() -> Self {
        FpsCounter {
            time: Instant::now(),
            frames: 0,
        }
    }

    pub fn count_frame(&mut self, label: std::fmt::Arguments<'_>) {
        self.frames += 1;
        let now = Instant::now();
        let duration = now - self.time;
        if duration >= Duration::from_secs(1) {
            self.time = now;
            echo!(
                "touchHLE: {} FPS: {:.2}",
                label,
                std::mem::take(&mut self.frames) as f32 / duration.as_secs_f32()
            );
        }
    }
}

/// 等比居中时空边的底图(见 [draw_backdrop])。纹理名只在创建它的 GL 上下文里有效,按上下文各存一份。
struct Backdrop {
    context: usize,
    /// 缩小过程中转用
    work: gles11::types::GLuint,
    /// 缩好的小图
    small: gles11::types::GLuint,
    frames: u32,
    last_used: Instant,
}
static BACKDROPS: std::sync::Mutex<Vec<Backdrop>> = std::sync::Mutex::new(Vec::new());

/// [2026-12-24 第二十轮] 等比居中时空出来的边:把画面缩到很小再放大铺满并压暗,垫在正片下面,看上去是一片柔和的颜色。
/// 以前直接拿整幅画面拉伸垫底,头像牌、「建造」「好友」会在空边里再出现一份暗影,像残影,还会引人去点。
/// 小图每 4 帧更新一次并与上一份混合:不闪,移动端也不用每帧多次回读画布。
/// 直接上屏与合成器(有浮层时)各用各的上下文、各有一份,隔了一阵才又轮到的那份还是旧场景的颜色,不混合,从当前画面重新起头。
///
/// 进入时:源画面绑定在 `GL_TEXTURE_2D`,顶点数组是全屏四边形,纹理坐标与纹理矩阵已按正片(含旋转)设好,矩阵模式为
/// `GL_TEXTURE`。离开时:源画面重新绑定;纹理坐标、纹理矩阵、视口由调用方改回去。
unsafe fn draw_backdrop(gles: &mut dyn GLES, full_size: (u32, u32)) {
    use gles11::types::*;

    const UPDATE_INTERVAL: u32 = 4;
    const FIRST: GLsizei = 128;
    const SMALL: GLsizei = 32;
    // 与 present_frame 的全屏四边形逐顶点对应、不带旋转的纹理坐标
    let tex_coords: [f32; 12] = [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];

    let mut source: GLint = 0;
    gles.GetIntegerv(gles11::TEXTURE_BINDING_2D, &mut source);
    let mut env_mode: GLint = 0;
    gles.GetTexEnviv(gles11::TEXTURE_ENV, gles11::TEXTURE_ENV_MODE, &mut env_mode);

    let context = sdl2::sys::SDL_GL_GetCurrentContext() as usize;
    let mut all = BACKDROPS.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    let known = all.iter().position(|b| b.context == context);
    let fresh = known.is_none_or(|i| now - all[i].last_used > Duration::from_millis(500));
    let index = known.unwrap_or_else(|| {
        let mut names: [GLuint; 2] = [0; 2];
        gles.GenTextures(2, names.as_mut_ptr());
        for name in names {
            gles.BindTexture(gles11::TEXTURE_2D, name);
            for (parameter, value) in [
                (gles11::TEXTURE_MIN_FILTER, gles11::LINEAR),
                (gles11::TEXTURE_MAG_FILTER, gles11::LINEAR),
                (gles11::TEXTURE_WRAP_S, gles11::CLAMP_TO_EDGE),
                (gles11::TEXTURE_WRAP_T, gles11::CLAMP_TO_EDGE),
            ] {
                gles.TexParameteri(gles11::TEXTURE_2D, parameter, value as _);
            }
        }
        gles.BindTexture(gles11::TEXTURE_2D, source as _);
        all.push(Backdrop {
            context,
            work: names[0],
            small: names[1],
            frames: 0,
            last_used: now,
        });
        all.len() - 1
    });
    let backdrop = &mut all[index];
    backdrop.last_used = now;
    if fresh {
        backdrop.frames = 0;
    }
    let update = backdrop.frames % UPDATE_INTERVAL == 0;
    backdrop.frames = backdrop.frames.wrapping_add(1);

    // 在画布左下角画成 size×size,再拷进 texture(画面随后会被铺底和正片盖住)
    let shrink_into = |gles: &mut dyn GLES, texture: GLuint, size: GLsizei| {
        gles.Viewport(0, 0, size, size);
        gles.DrawArrays(gles11::TRIANGLES, 0, 6);
        gles.BindTexture(gles11::TEXTURE_2D, texture);
        gles.CopyTexImage2D(gles11::TEXTURE_2D, 0, gles11::RGB as _, 0, 0, size, size, 0);
    };
    if update {
        shrink_into(gles, backdrop.work, FIRST);
    }
    gles.TexCoordPointer(2, gles11::FLOAT, 0, tex_coords.as_ptr() as *const GLvoid);
    gles.LoadIdentity();
    gles.TexEnvi(gles11::TEXTURE_ENV, gles11::TEXTURE_ENV_MODE, gles11::MODULATE as _);
    if update {
        shrink_into(gles, backdrop.work, SMALL);
        if !fresh {
            gles.BindTexture(gles11::TEXTURE_2D, backdrop.small);
            gles.DrawArrays(gles11::TRIANGLES, 0, 6);
            gles.BindTexture(gles11::TEXTURE_2D, backdrop.work);
            gles.Enable(gles11::BLEND);
            gles.BlendFunc(gles11::SRC_ALPHA, gles11::ONE_MINUS_SRC_ALPHA);
            gles.Color4f(1.0, 1.0, 1.0, 0.35);
        }
        shrink_into(gles, backdrop.small, SMALL);
        gles.Disable(gles11::BLEND);
    }
    gles.BindTexture(gles11::TEXTURE_2D, backdrop.small);
    gles.Color4f(0.6, 0.6, 0.6, 1.0);
    gles.Viewport(0, 0, full_size.0 as _, full_size.1 as _);
    gles.DrawArrays(gles11::TRIANGLES, 0, 6);

    gles.Color4f(1.0, 1.0, 1.0, 1.0);
    gles.TexEnvi(gles11::TEXTURE_ENV, gles11::TEXTURE_ENV_MODE, env_mode);
    gles.BindTexture(gles11::TEXTURE_2D, source as _);
}

/// Present the the latest frame (e.g. the app's splash screen or rendering
/// output), provided as a texture bound to `GL_TEXTURE_2D`, by drawing it on
/// the window. It may be rotated, scaled and/or letterboxed as necessary. The
/// virtual cursor is also drawn if it should be currently visible.
///
/// The provided context must be current.
pub unsafe fn present_frame(
    gles: &mut dyn GLES,
    viewport: (u32, u32, u32, u32),
    // [MoleWorld 智能分辨率] 完整 drawable 尺寸(窗口全区)。当 --ambient-fill 且 viewport 小于它
    // (等比居中留 letterbox)时,空白处用画面的柔和底色([draw_backdrop])填充代替黑边。传 viewport 的宽高即等于
    // 「无补边」(letterbox=0 时本就无空白)。
    full_size: (u32, u32),
    rotation_matrix: Matrix<2>,
    virtual_cursor_visible_at: Option<(f32, f32, bool)>,
    // [MoleWorld iOS] 窗口的默认 framebuffer:桌面/安卓=0(=窗口);iOS=SDL 绑到 CAEAGLLayer
    // 的非 0 viewFramebuffer。绘制前必须绑定它,否则 iOS 上画进空的 FBO 0 → 窗口灰屏不显示。
    default_framebuffer: gles11::types::GLuint,
) {
    // While this is a generic utility, it is closely tied to
    // crate::frameworks::opengles::eagl::present_renderbuffer, which handles
    // backing up and restoring OpenGL ES state that this function might touch,
    // so these need to be updated in tandem.

    use gles11::types::*;

    // [MoleWorld iOS] 绘制前绑定窗口的默认 framebuffer(绘制目标)。桌面/安卓 default_framebuffer=0
    // (=窗口);iOS 上由各 present 路径传入【该 context 自己的 viewFramebuffer】(splash/composition
    // 走 internal_gl_ins,其 viewFramebuffer=1)。★iOS 的 SDL swap 走 [presentRenderbuffer:],呈现
    // GL_RENDERBUFFER 当前绑定——故各路径在 swap 前还必须把【该 context 的 viewRenderbuffer】绑回
    // GL_RENDERBUFFER(见 composition.rs / window.rs splash 的 swap 前 BindRenderbufferOES),否则黑屏。
    gles.BindFramebufferOES(gles11::FRAMEBUFFER_OES, default_framebuffer);

    // Draw the quad
    gles.Viewport(
        viewport.0 as _,
        viewport.1 as _,
        viewport.2 as _,
        viewport.3 as _,
    );
    gles.ClearColor(0.0, 0.0, 0.0, 1.0);
    gles.Clear(gles11::COLOR_BUFFER_BIT | gles11::DEPTH_BUFFER_BIT | gles11::STENCIL_BUFFER_BIT);
    gles.BindBuffer(gles11::ARRAY_BUFFER, 0);
    let vertices: [f32; 12] = [
        -1.0, -1.0, -1.0, 1.0, 1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0,
    ];
    gles.EnableClientState(gles11::VERTEX_ARRAY);
    gles.VertexPointer(2, gles11::FLOAT, 0, vertices.as_ptr() as *const GLvoid);
    // [MoleWorld iOS] 把纹理单元锁回 0:present 用单元 0 的纹理采样,texcoord 客户端数组也
    // 必须设到单元 0。游戏/合成器可能把 GL_ACTIVE_TEXTURE / GL_CLIENT_ACTIVE_TEXTURE 停在
    // 别的单元;那样 present 的 TexCoordPointer+EnableClientState(TEXTURE_COORD_ARRAY) 会落到
    // 错误单元,而采样用的单元 0 没有 texcoord 数组 → 该单元 texcoord 取默认 (0,0) → 整块四
    // 边形采样到纹理 (0,0) 角(合成 RT 的角是 Clear 的黑)→ 纯黑。原生 iOS GLES1 严格按单元
    // 取数,桌面 gl2 翻译层凑巧不受影响(故 Mac 正常)。仅 iOS。
    #[cfg(target_os = "ios")]
    {
        gles.ActiveTexture(gles11::TEXTURE0);
        gles.ClientActiveTexture(gles11::TEXTURE0);
    }
    #[allow(unused_mut)]
    let mut tex_coords: [f32; 12] = [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
    gles.MatrixMode(gles11::TEXTURE);
    // [MoleWorld iOS] The orientation rotation must NOT be applied via the
    // GL_TEXTURE matrix on the device: that rotates the texcoords around the
    // ORIGIN, pushing them outside [0,1]; with CLAMP_TO_EDGE the whole quad then
    // samples one edge → the image smears into vertical bands. Instead rotate
    // the texcoords around their CENTRE (0.5,0.5) on the CPU and keep the
    // texture matrix identity (a centred rotation keeps the unit square in
    // place). Desktop keeps the matrix form unchanged (it renders correctly and
    // we don't want to risk a regression on the working path).
    #[cfg(target_os = "ios")]
    {
        let mut i = 0;
        while i < tex_coords.len() {
            let [s, t] = rotation_matrix.transform([tex_coords[i] - 0.5, tex_coords[i + 1] - 0.5]);
            tex_coords[i] = s + 0.5;
            tex_coords[i + 1] = t + 0.5;
            i += 2;
        }
        gles.LoadIdentity();
    }
    #[cfg(not(target_os = "ios"))]
    let matrix = Matrix::<4>::from(&rotation_matrix);
    #[cfg(not(target_os = "ios"))]
    gles.LoadMatrixf(matrix.columns().as_ptr() as *const _);
    gles.EnableClientState(gles11::TEXTURE_COORD_ARRAY);
    gles.TexCoordPointer(2, gles11::FLOAT, 0, tex_coords.as_ptr() as *const GLvoid);
    gles.Enable(gles11::TEXTURE_2D);

    // [MoleWorld 智能分辨率·环境补边] --ambient-fill:等比居中留了 letterbox 空白时,先垫一层画面本身的
    // 柔和底色,再在中间画锐利正片 → 空边不是黑边。
    // [2026-10-24 iPhone Duo] 手机、平板铺屏模式下画布比例偏离而改为等比放置时(见 Window::viewport),空边同样补上。
    let ambient = (crate::window::ambient_fill_active() || crate::window::canvas_letterbox_active())
        && (viewport.2 < full_size.0 || viewport.3 < full_size.1);
    if ambient {
        draw_backdrop(gles, full_size);
        gles.TexCoordPointer(2, gles11::FLOAT, 0, tex_coords.as_ptr() as *const GLvoid);
        #[cfg(not(target_os = "ios"))]
        gles.LoadMatrixf(matrix.columns().as_ptr() as *const _);
        gles.Viewport(
            viewport.0 as _,
            viewport.1 as _,
            viewport.2 as _,
            viewport.3 as _,
        );
    }

    gles.DrawArrays(gles11::TRIANGLES, 0, 6);
    // [扫描修 2026-09-15] 这里曾有 iOS 专属「三角定位诊断角块」(左上品红实心 + 右上采样纹理中心),
    // 是黑屏排查的临时脚手架,每帧叠画在真机屏幕上,已删除,勿复活。上方的纹理单元锁 TEXTURE0、
    // texcoord 绕中心旋转,以及紧接着的 LoadIdentity 都是黑屏真修复,必须保留。
    // clean this up so we don't need to worry about it in e.g. Core Animation
    gles.LoadIdentity();

    // Display virtual cursor
    if let Some((x, y, pressed)) = virtual_cursor_visible_at {
        let (vx, vy, vw, vh) = viewport;
        let x = x - vx as f32;
        let y = y - vy as f32;

        gles.DisableClientState(gles11::TEXTURE_COORD_ARRAY);
        gles.Disable(gles11::TEXTURE_2D);

        gles.Enable(gles11::BLEND);
        gles.BlendFunc(gles11::ONE, gles11::ONE_MINUS_SRC_ALPHA);
        gles.Color4f(0.0, 0.0, 0.0, if pressed { 2.0 / 3.0 } else { 1.0 / 3.0 });

        let radius = 10.0;

        let mut vertices = vertices;
        for i in (0..vertices.len()).step_by(2) {
            vertices[i] = (vertices[i] * radius + x) / (vw as f32 / 2.0) - 1.0;
            vertices[i + 1] = 1.0 - (vertices[i + 1] * radius + y) / (vh as f32 / 2.0);
        }
        gles.VertexPointer(2, gles11::FLOAT, 0, vertices.as_ptr() as *const GLvoid);
        gles.DrawArrays(gles11::TRIANGLES, 0, 6);
    }

    // [MoleWorld DIAG] Snapshot the presented frame to disk so the developer can
    // see the game without a host screenshot (the window is on its own macOS
    // Space and can't be captured). Throttled internally.
    let dumped = if crate::window::test_canvas_active() {
        (0, 0, full_size.0, full_size.1)
    } else {
        viewport
    };
    crate::mole_diag::maybe_dump_frame(gles, dumped);
}
