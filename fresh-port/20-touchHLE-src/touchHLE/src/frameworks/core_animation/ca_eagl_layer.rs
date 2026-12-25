/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `CAEAGLLayer`.

use super::ca_layer::CALayerHostObject;
use crate::frameworks::core_graphics::cg_affine_transform::CGAffineTransform;
use crate::frameworks::core_graphics::{CGPoint, CGRect, CGSize};
use crate::matrix::Matrix;
use crate::objc::{id, msg, msg_class, nil, objc_classes, Class, ClassExports, ObjC};
use crate::Environment;

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation CAEAGLLayer: CALayer

// EAGLDrawable implementation (the only one)

- (id)drawableProperties {
    // FIXME: do we need to return an empty dictionary rather than nil?
    env.objc.borrow::<CALayerHostObject>(this).drawable_properties
}

- (())setDrawableProperties:(id)props { // NSDictionary<NSString*, id>*
    let props: id = msg![env; props copy];
    env.objc.borrow_mut::<CALayerHostObject>(this).drawable_properties = props;
}

@end

};

// [2026-10-06 第十轮 R10-A2;2026-12-24 起各平台共用] 最近一次认出全屏层时,被跳过的「没在输入的小浮层」(压在游戏画面之上、本该看得见:
// 公告板正文 UITextView、好友界面右上角的搜索框)。直接上屏不经合成器,原先有它们在就整屏改走合成器,好友界面因此比村里
// 费两三倍处理器;现在合成器据此只把它们另画一张透明画布,出帧时叠加到游戏画面上(见 composition.rs 的浮层合成与
// eagl::draw_overlay_texture)。没认出全屏层或没跳过任何浮层时为空。只在主线程用。
thread_local! {
    static SKIPPED_OVERLAYS: std::cell::RefCell<Vec<id>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 最近一次认出全屏层时被跳过的小浮层(见 SKIPPED_OVERLAYS)。
pub fn skipped_overlays() -> Vec<id> {
    SKIPPED_OVERLAYS.with(|s| s.borrow().clone())
}

/// If there is an opaque `CAEAGLLayer` that covers the entire screen, this
/// returns a pointer to it. Otherwise, it returns [nil].
///
/// To avoid a state management nightmare, we want to have an internal OpenGL ES
/// context for compositing, separate from any OpenGL ES contexts the app uses
/// for its rendering. When we have a `CAEAGLLayer` though, we need to transfer
/// a rendered frame from the app's context to the compositor's context, and
/// unfortunately the most practical way to do this is `glReadPixels()`, which
/// is highly inefficient. To make things efficient, then, we have a shortcut:
/// if the result of composition would be identical to the rendered frame, i.e.
/// there's a single full-screen layer, we skip transferring between contexts
/// and present it directly from the app's context. This function is used to
/// determine when that will happen.
pub fn find_fullscreen_eagl_layer(env: &mut Environment) -> id {
    find_fullscreen_eagl_layer_and_rotation(env).map_or(nil, |(layer, _)| layer)
}

/// 同上,另外返回图层连同各级上级累计的旋转。直接上屏时要把它与窗口方向的旋转相乘,否则画面侧倒。
///
/// [2026-12-24 第二十轮] 横屏游戏的根视图带 90° 旋转(见 ui_window.rs 的 addSubview:),原来只认不带旋转的层,于是每帧
/// 都要把整屏读回内存、再整屏传回显卡、来回切两次图形上下文。安卓机上这条慢路把帧率拖到二三十帧,电脑上也占主线程
/// 忙时的一半。现在 90° 的整数倍旋转也认。
pub fn find_fullscreen_eagl_layer_and_rotation(env: &mut Environment) -> Option<(id, Matrix<2>)> {
    // [MoleWorld] 编辑文本时强制走合成路径,否则 UITextField/UILabel 的逐字符更新永远不上屏:直接上屏只呈现游戏自己的
    // 渲染缓冲,合成器又会因为有全屏层而早退,UIKit 浮层没人画。走慢路时 presentRenderbuffer: 会存 presented_pixels 当底图,
    // 所以合成时游戏画面和输入框文字一起显示。
    SKIPPED_OVERLAYS.with(|s| s.borrow_mut().clear());
    let mut skipped: Vec<id> = Vec::new();
    if env.options.force_composition || crate::window::mole_text_input_active() {
        return None;
    }

    let windows = env.framework_state.uikit.ui_view.ui_window.windows.clone();
    // Assumes the windows in the list are ordered back-to-front.
    // TODO: this may not be correct once we support windowLevel.
    let top_window = windows
        .iter()
        .rev()
        .copied()
        .find(|&window| !msg![env; window isHidden])?;

    let screen_bounds: CGRect = {
        let screen: id = msg_class![env; UIScreen mainScreen];
        msg![env; screen bounds]
    };

    let mut layer: id = msg![env; top_window layer];
    // 每一层都必须正好盖满上一级。
    let mut expected: CGSize = screen_bounds.size;
    let mut rotation = Matrix::<2>::identity();

    // Descend through the hierarchy, looking only at the topmost visible layer
    // in each list of children, since that should be the one on top.
    // TODO: this is not correct once we support zPosition.
    loop {
        assert!(layer != nil);

        let layer_host_obj: &CALayerHostObject = env.objc.borrow(layer);

        // This is stricter than it should be. In theory we should accumulate
        // the transforms and handle different anchor points etc, but real apps
        // probably only use this common case.
        // [同步 iOS 2026-09-16] 尺寸/位置比较带容差(移植自 iOS 分支 1f4f66b):--fill-screen 算出的逻辑屏
        // (如 1188×768)经 guest 的 frame→bounds 浮点换算后会带尾差(768.00006),精确相等会把真正的全屏层
        // 判成"不是全屏" → 每帧掉进慢合成路径(整屏像素来回拷)。4:3 的 1024/768 全是整数所以从没暴露。
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        let bounds = layer_host_obj.bounds;
        let position = layer_host_obj.position;
        let turn = quarter_turn(layer_host_obj.affine_transform)?;
        if turn != Matrix::<2>::identity() && !accept_rotated_layer() {
            return None;
        }
        // 转 90°/270° 的层,宽高与上一级相反。
        let (width, height) = if turn.columns()[0][0] == 0.0 {
            (bounds.size.height, bounds.size.width)
        } else {
            (bounds.size.width, bounds.size.height)
        };
        if !(near(width, expected.width) && near(height, expected.height))
            || !(near(bounds.origin.x, 0.0) && near(bounds.origin.y, 0.0))
            || layer_host_obj.anchor_point != (CGPoint { x: 0.5, y: 0.5 })
            || !(near(position.x, expected.width / 2.0) && near(position.y, expected.height / 2.0))
            || layer_host_obj.hidden
            || layer_host_obj.opacity != 1.0
        {
            return None;
        }
        rotation = turn.multiply(&rotation);
        expected = bounds.size;

        // 隐藏的子层合成器本来就不画,跳过(游戏会把用过的输入框藏起来留在图层树上)。没在输入的小浮层也跳过,记下来另外叠加。
        let mut next = None;
        for sub in layer_host_obj.sublayers.clone().into_iter().rev() {
            if env.objc.borrow::<CALayerHostObject>(sub).hidden {
                continue;
            }
            if overlay_is_ignorable(env, sub, screen_bounds.size) {
                skipped.push(sub);
                continue;
            }
            next = Some(sub);
            break;
        }
        match next {
            Some(next) => layer = next,
            None => break,
        }
    }

    if !env.objc.borrow::<CALayerHostObject>(layer).opaque {
        return None;
    }

    let ca_eagl_layer_class: Class = msg_class![env; CAEAGLLayer class];
    if !msg![env; layer isKindOfClass:ca_eagl_layer_class] {
        return None;
    }

    for window in windows {
        let window_layer: id = msg![env; window layer];
        if has_animation(&env.objc, window_layer) {
            return None;
        }
    }

    SKIPPED_OVERLAYS.with(|s| *s.borrow_mut() = skipped);
    Some((layer, rotation))
}

/// 找全屏层时能不能跳过这个子层、改由合成器单独叠加:面积不到半屏,而且背后的视图没在编辑、也不是第一响应者
/// (正在输入的控件必须走完整合成,否则看不见自己打的字)。`MOLE_FASTPATH_OVERLAY=0` 关闭,画面有疑问时用来对照。
fn overlay_is_ignorable(env: &mut Environment, layer: id, screen: CGSize) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("MOLE_FASTPATH_OVERLAY").map_or(true, |v| v != "0")) {
        return false;
    }
    let (size, delegate) = {
        let host_obj: &CALayerHostObject = env.objc.borrow(layer);
        (host_obj.bounds.size, host_obj.delegate)
    };
    if size.width * size.height >= screen.width * screen.height * 0.5 {
        return false;
    }
    for name in ["isEditing", "isFirstResponder"] {
        if delegate != nil
            && env
                .objc
                .object_has_method_named(&env.mem, delegate, name)
        {
            let sel = env.objc.register_host_selector(name.to_string(), &mut env.mem);
            let busy: bool = crate::objc::msg_send(env, (delegate, sel));
            if busy {
                return false;
            }
        }
    }
    true
}

/// 调试用(`dev layers`):列出各窗口的图层树,找是什么盖在游戏画面上、让它不能直接上屏。
pub fn describe_layers(env: &mut Environment) -> String {
    fn walk(env: &mut Environment, layer: id, depth: usize, out: &mut String) {
        let host = env.objc.borrow::<CALayerHostObject>(layer).clone();
        let owner: id = msg![env; layer delegate];
        let owner = if owner == nil { layer } else { owner };
        let class = ObjC::read_isa(owner, &env.mem);
        let name = env.objc.try_get_class_name(class).unwrap_or("?").to_string();
        let (o, s) = (host.bounds.origin, host.bounds.size);
        out.push_str(&format!(
            "\n{}{} 位置({:.0},{:.0}) 大小{:.0}x{:.0} 原点({:.0},{:.0}){}{}{} 透明度{} 内容{} 位图{} 动画{}",
            "  ".repeat(depth),
            name,
            { host.position.x },
            { host.position.y },
            { s.width },
            { s.height },
            { o.x },
            { o.y },
            if host.hidden { " 隐藏" } else { "" },
            if host.opaque { " 不透明" } else { "" },
            if host.background_color.is_some() { " 有底色" } else { "" },
            host.opacity,
            host.contents != nil,
            host.cg_context.is_some(),
            host.animations.len() + host.anonymous_animations.len(),
        ));
        for sub in host.sublayers {
            walk(env, sub, depth + 1, out);
        }
    }
    let mut out = String::new();
    for window in env.framework_state.uikit.ui_view.ui_window.windows.clone() {
        let layer: id = msg![env; window layer];
        walk(env, layer, 0, &mut out);
    }
    out
}

/// 带 90° 旋转的根视图是否也认作能直接上屏的全屏层。`MOLE_FASTPATH=0` 关闭,画面有疑问时用来对照。
fn accept_rotated_layer() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("MOLE_FASTPATH") {
        Ok(value) => value != "0",
        // [2026-12-24 省电] 电脑上也直接上屏。经合成器每帧要整屏读回内存、逐像素改一遍、再整屏传回显卡,还要来回切两次
        // 图形上下文;同机同时跑,直接上屏少用约三成处理器时间,帧率不变。
        Err(_) => !cfg!(target_os = "ios"),
    })
}

/// 变换是 0°/90°/180°/270° 的纯旋转时返回它的旋转矩阵(已取整),否则返回 None。
fn quarter_turn(transform: CGAffineTransform) -> Option<Matrix<2>> {
    let CGAffineTransform { a, b, c, d, tx, ty } = transform;
    let near = |x: f32, y: f32| (x - y).abs() < 0.001;
    if !near(tx, 0.0) || !near(ty, 0.0) {
        return None;
    }
    [(1.0f32, 0.0f32), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)]
        .into_iter()
        .find(|&(cos, sin)| near(a, cos) && near(b, sin) && near(c, -sin) && near(d, cos))
        .map(|(cos, sin)| Matrix::from_columns([[cos, sin], [-sin, cos]]))
}

/// 图层树里有没有还没播完的动画。动画的开始、结束回调只由合成器派发(见 recomposite_if_necessary 末尾),
/// 有动画时合成器不能停,否则回调永远不来。访问范围与合成器一致:隐藏的层只看它自己。
fn has_animation(objc: &ObjC, layer: id) -> bool {
    let host_obj = objc.borrow::<CALayerHostObject>(layer);
    !host_obj.animations.is_empty()
        || !host_obj.anonymous_animations.is_empty()
        || (!host_obj.hidden && host_obj.sublayers.iter().any(|&sub| has_animation(objc, sub)))
}

/// For use by `EAGLContext` when presenting to a `CAEAGLLayer`:
/// [std::mem::take]s the buffer used to hold the pixels. It should be passed
/// back to [present_pixels] once it has been filled.
pub fn get_pixels_vec_for_presenting(env: &mut Environment, layer: id) -> Vec<u8> {
    env.objc
        .borrow_mut::<CALayerHostObject>(layer)
        .presented_pixels
        .take()
        .map(|(vec, _width, _height)| vec)
        .unwrap_or_default()
}

/// For use by `EAGLContext` when presenting to a `CAEAGLLayer`: provide the new
/// frame rendered by the app, so it can be used when compositing. The buffer
/// should have been obtained with [get_pixels_vec_for_presenting] before
/// filling. The data must be in RGBA8 format.
pub fn present_pixels(env: &mut Environment, layer: id, pixels: Vec<u8>, width: u32, height: u32) {
    let host_obj = env.objc.borrow_mut::<CALayerHostObject>(layer);
    host_obj.presented_pixels = Some((pixels, width, height));
    host_obj.gles_texture_is_up_to_date = false;
}
