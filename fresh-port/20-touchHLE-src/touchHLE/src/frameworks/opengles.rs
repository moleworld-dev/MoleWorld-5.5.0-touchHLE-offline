/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! OpenGL ES and EAGL.
//!
//! This module is specific to OpenGL ES's role as a part of the iPhone OS API
//! surface. See [crate::gles] for other uses and a discussion of the broader
//! topic.

mod eagl;
// [2026-10-06] 合成器在 iOS 上借游戏上下文的视图呈现画布(见 eagl::present_composited_pixels_in_guest_view)。
#[cfg(target_os = "ios")]
pub(crate) use eagl::present_composited_pixels_in_guest_view;
pub(crate) mod gles_guest;

pub use eagl::refresh_direct_frame;
// 直接上屏时叠加小浮层(见 eagl::upload_fastpath_overlay_region)。
pub(crate) use eagl::{set_fastpath_overlay_inactive, upload_fastpath_overlay_region};

use touchHLE_gl_bindings::gles11::types::GLenum;

use crate::mem::ConstPtr;

pub const DYLIB: crate::dyld::HostDylib = crate::dyld::HostDylib {
    path: "/System/Library/Frameworks/OpenGLES.framework/OpenGLES",
    aliases: &[],
    class_exports: &[eagl::CLASSES],
    constant_exports: &[eagl::CONSTANTS],
    function_exports: &[gles_guest::FUNCTIONS],
};

#[derive(Default)]
pub struct State {
    // 线程 0 固定为主线程，逐次绘图直接读写同一个槽。其他线程仍各有独立上下文。
    main_ctx: Option<crate::objc::id>,
    current_ctxs: rustc_hash::FxHashMap<crate::ThreadId, Option<crate::objc::id>>,
    strings_cache: std::collections::HashMap<GLenum, ConstPtr<u8>>,
    /// 最近一帧是绕过合成器直接上屏的:(渲染缓冲, 它绑定的图层)。合成器重新接手时据此补读这一帧。
    direct_frame: Option<(touchHLE_gl_bindings::gles11::types::GLuint, crate::objc::id)>,
}
impl State {
    fn current_ctx_for_thread(&mut self, thread: crate::ThreadId) -> &mut Option<crate::objc::id> {
        if thread == 0 {
            &mut self.main_ctx
        } else {
            self.current_ctxs.entry(thread).or_insert(None)
        }
    }
}

fn sync_context<'objc, 'win: 'objc>(
    state: &mut State,
    objc: &'objc mut crate::objc::ObjC,
    window: &'win mut crate::window::Window,
    current_thread: crate::ThreadId,
) -> Box<dyn crate::gles::GLES + 'objc> {
    let gles_ctx = get_thread_context(state, objc, current_thread);
    gles_ctx.make_current(window)
}

fn get_thread_context<'objc>(
    state: &mut State,
    objc: &'objc mut crate::objc::ObjC,
    current_thread: crate::ThreadId,
) -> &'objc mut dyn crate::gles::GLESContext {
    let current_ctx = state.current_ctx_for_thread(current_thread);
    let host_obj = objc.borrow_mut::<eagl::EAGLContextHostObject>(current_ctx.unwrap());
    let gles_ctx = host_obj.gles_ctx.as_deref_mut().unwrap();
    gles_ctx
}

#[cfg(test)]
mod tests {
    use super::State;
    use crate::mem::Ptr;

    #[test]
    fn context_switches_are_local_to_the_guest_thread() {
        let mut state = State::default();
        let a = Some(Ptr::from_bits(0x10000));
        let b = Some(Ptr::from_bits(0x20000));
        assert_eq!(*state.current_ctx_for_thread(0), None);
        *state.current_ctx_for_thread(0) = a;
        assert_eq!(*state.current_ctx_for_thread(2), None);
        *state.current_ctx_for_thread(2) = b;
        *state.current_ctx_for_thread(1) = a;
        *state.current_ctx_for_thread(0) = None;
        assert_eq!(*state.current_ctx_for_thread(2), b);
        assert_eq!(*state.current_ctx_for_thread(1), a);
        *state.current_ctx_for_thread(0) = b;
        *state.current_ctx_for_thread(2) = None;
        assert_eq!(*state.current_ctx_for_thread(0), b);
        assert_eq!(*state.current_ctx_for_thread(2), None);
    }
}
