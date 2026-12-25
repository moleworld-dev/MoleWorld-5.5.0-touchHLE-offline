/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The Audio Toolbox framework.

use crate::audio::openal::{OpenAL, OpenALContext, OpenALManager};

/// Macro for checking if an argument is null and returning `paramErr` if so.
/// This seems to be what the real Audio Toolbox does, and some apps rely on it.
macro_rules! return_if_null {
    ($param:ident) => {
        if $param.is_null() {
            log_dbg!(
                "Got NULL parameter {}, returning paramErr in {} on line {}",
                stringify!($param),
                file!(),
                line!()
            );
            return crate::frameworks::carbon_core::paramErr;
        }
    };
}

pub mod audio_components;
pub mod audio_file;
pub mod audio_queue;
pub mod audio_services;
pub mod audio_session;
pub mod audio_unit;
pub mod extended_audio_file;

pub const DYLIB: crate::dyld::HostDylib = crate::dyld::HostDylib {
    path: "/System/Library/Frameworks/AudioToolbox.framework/AudioToolbox",
    aliases: &[],
    class_exports: &[],
    constant_exports: &[],
    function_exports: &[
        audio_components::FUNCTIONS,
        audio_file::FUNCTIONS,
        audio_queue::FUNCTIONS,
        audio_services::FUNCTIONS,
        audio_session::FUNCTIONS,
        audio_unit::FUNCTIONS,
        extended_audio_file::FUNCTIONS,
    ],
};

#[derive(Default)]
pub struct State {
    audio_file: audio_file::State,
    audio_queue: audio_queue::State,
    audio_services: audio_services::State,
    audio_components: audio_components::State,
    audio_session: audio_session::State,
    al_context: LazyALContext,
    extended_audio_file: extended_audio_file::State,
}
impl State {
    pub fn make_al_context_current<'s, 'manager: 's>(
        &'s mut self,
        manager: &'manager mut OpenALManager,
    ) -> OpenAL<'s> {
        self.al_context.make_al_context_current(manager)
    }
}

#[derive(Default)]
pub struct LazyALContext(Option<OpenALContext>);

impl LazyALContext {
    pub fn make_al_context_current<'s, 'manager: 's>(
        &'s mut self,
        manager: &'manager mut OpenALManager,
    ) -> OpenAL<'s> {
        self.get_context(manager).make_current(manager)
    }
    pub fn get_context(&mut self, manager: &mut OpenALManager) -> &mut OpenALContext {
        if self.0.is_none() {
            // [2026-12-24 第二十轮] 播放设备在、声音流却起不来时(被别的程序独占、系统声音服务停了),原版音效引擎仍算可用、照样
            // 放音乐,以前走到这里就退出。一台播放设备都没有时原版自己(-[CDSoundEngine _initOpenAL]@0x2fe252)判空、
            // 不放音乐,走不到这里。
            let context = OpenALContext::new(manager).unwrap_or_else(|e| {
                log!("[音频] 没有可用的播放设备({}),这一局不出声", e);
                OpenALContext::new_silent(manager).unwrap()
            });
            log_dbg!("New internal OpenAL context ({:?})", context);
            self.0 = Some(context);
        }
        self.0.as_mut().unwrap()
    }
}
