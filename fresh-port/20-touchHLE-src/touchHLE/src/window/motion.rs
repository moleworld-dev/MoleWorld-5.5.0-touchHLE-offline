// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! “左左右右”仍然读取 UIAcceleration。用陀螺仪跟随快速倾斜，
//! 用加速度计测得的重力方向消除积分漂移。两个输入都保持在同一机身坐标系。

use std::cell::Cell;
use std::time::Instant;

type Vector = [f32; 3];
const FLAT: Vector = [0.0, 0.0, -1.0];

#[derive(Default)]
pub(super) struct Tilt(Cell<Option<(Instant, Vector)>>);

fn cross([x, y, z]: Vector, [a, b, c]: Vector) -> Vector {
    [y * c - z * b, z * a - x * c, x * b - y * a]
}

fn norm2([x, y, z]: Vector) -> f32 {
    x * x + y * y + z * z
}

impl Tilt {
    pub(super) fn reset(&self) {
        self.0.set(None);
    }

    /// 加速度以 g 为单位，角速度以弧度每秒为单位。只在游戏请求数据时计算。
    pub(super) fn sample(
        &self,
        now: Instant,
        accel: Option<Vector>,
        gyro: Option<Vector>,
    ) -> Vector {
        let Some(accel) = accel.filter(|a| (0.01..=256.0).contains(&norm2(*a))) else {
            // 部分设备开启传感器后先返回全零，避免把它交给原版做除法。
            return match self.0.get() {
                Some((last, g)) if now.saturating_duration_since(last).as_secs_f32() <= 0.1 => g,
                _ => FLAT,
            };
        };
        let Some(omega) = gyro.filter(|w| norm2(*w) <= 40.0 * 40.0) else {
            // 没有陀螺仪或读取失败，保留原来的加速度计操作。
            self.reset();
            return accel;
        };
        let length = norm2(accel).sqrt();
        let measured = accel.map(|a| a / length);
        let result = match self.0.get() {
            Some((last, g))
                if now.saturating_duration_since(last).as_secs_f32() <= 0.1
                    && g[0] * measured[0] + g[1] * measured[1] + g[2] * measured[2] > -0.95 =>
            {
                let dt = now.saturating_duration_since(last).as_secs_f32();
                // 机身转动时，重力在机身坐标中的变化率为 g × ω。
                // 用半角向量构造旋转，避免逐帧求欧拉角和横竖屏切换时的奇异点。
                let half = omega.map(|v| v * dt * 0.5);
                let first = cross(g, half);
                let second = cross(first, half);
                let k = 2.0 / (1.0 + norm2(half));
                // 快速平移时加速度偏离 1g，减小它对倾斜方向的影响。
                let tau = if (length - 1.0).abs() > 0.2 {
                    0.5
                } else {
                    0.08
                };
                let weight = dt / (tau + dt);
                let blended = std::array::from_fn(|i| {
                    let predicted = g[i] + k * (first[i] + second[i]);
                    predicted + weight * (measured[i] - predicted)
                });
                let magnitude = norm2(blended).sqrt();
                if magnitude < 0.1 {
                    measured
                } else {
                    blended.map(|v| v / magnitude)
                }
            }
            // 首次采样、明显断流或重力方向已接近完全相反，不积累暂停期间的角速度。
            _ => measured,
        };
        self.0.set(Some((now, result)));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn follows_both_directions_and_settles() {
        for sign in [-1.0, 1.0] {
            let tilt = Tilt::default();
            let start = Instant::now();
            let at = |n| start + Duration::from_millis(n * 16u64);
            let spin = [sign * 2.0, 0.0, 0.0];
            tilt.sample(at(0), Some(FLAT), Some(spin));
            // 即使加速度计还没跟上，陀螺仪也应当改变方向。
            let mut v = tilt.sample(at(1), Some(FLAT), Some(spin));
            assert!(v[1] * sign < -0.02);
            for i in 2..=24 {
                let angle = sign * i as f32 * 0.032;
                v = tilt.sample(at(i), Some([0.0, -angle.sin(), -angle.cos()]), Some(spin));
            }
            assert!((v[1] + sign * 0.768f32.sin()).abs() < 0.01);
            for i in 25..=64 {
                v = tilt.sample(at(i), Some(FLAT), Some([0.01, 0.0, 0.0]));
            }
            assert!(v[1].abs() < 0.005);
        }
    }

    #[test]
    fn missing_or_invalid_sensor() {
        let tilt = Tilt::default();
        let start = Instant::now();
        let a = [0.1, 0.25, -0.95];
        assert_eq!(tilt.sample(start, Some(a), None), a);
        assert_eq!(tilt.sample(start, Some(a), Some([f32::NAN; 3])), a);
        for bad in [None, Some([0.0; 3]), Some([f32::INFINITY; 3])] {
            assert_eq!(tilt.sample(start, bad, Some([1.0; 3])), FLAT);
        }
    }

    #[test]
    fn rejects_brief_shake_and_recovers_from_dropouts() {
        let tilt = Tilt::default();
        let t = Instant::now();
        let still = Some([0.0; 3]);
        tilt.sample(t, Some(FLAT), still);
        let v = tilt.sample(t + Duration::from_millis(16), Some([0.0, 1.0, -1.0]), still);
        assert!(v[1].abs() < 0.03);
        assert_eq!(tilt.sample(t + Duration::from_millis(32), None, still), v);
        let v = tilt.sample(t + Duration::from_millis(48), Some([0.0, 0.0, 1.0]), still);
        assert_eq!(v, [0.0, 0.0, 1.0]);
        assert_eq!(tilt.sample(t + Duration::from_secs(1), None, still), FLAT);
    }

    #[test]
    fn resume_and_reopen_ignore_old_motion() {
        let tilt = Tilt::default();
        let start = Instant::now();
        let tilted = [0.0, 1.0, 0.0];
        tilt.sample(start, Some(FLAT), Some([0.0; 3]));
        let after = start + Duration::from_secs(5);
        assert_eq!(tilt.sample(after, Some(tilted), Some([4.0; 3])), tilted);
        tilt.reset();
        assert_eq!(tilt.sample(after, Some(FLAT), Some([4.0; 3])), FLAT);
    }
}
