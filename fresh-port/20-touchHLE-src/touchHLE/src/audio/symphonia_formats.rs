/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Quick-and-dirty decoding of miscellaneous formats (MP3, AAC) to linear PCM.
//!
//! This should be the only module in touchHLE that makes use of [symphonia].
//! For AAC, Only the LC profile and MPEG-4 container format are supported (see
//! feature list in Cargo.toml).

use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use symphonia::core::audio::AudioSpec;
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_ADPCM_IMA_QT, CODEC_ID_ADPCM_IMA_WAV, CODEC_ID_ALAC, CODEC_ID_MP3,
    CODEC_ID_PCM_S16LE,
};
use symphonia::core::codecs::audio::AudioDecoder;
use symphonia::core::formats::FormatReader;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::packet::Packet;

/// 达到这个大小的 MP3 走 [decode_long_mp3]。游戏的音效最大 133 KB,背景音乐、小游戏和剧情音乐最小
/// 163 KB,分界取在中间。唯一的例外是雨声 FX_004(311 KB):它是音效,会被一次读完,主线程要等后台
/// 解完整首,耗时和原来相当;它又是常驻音效,一次启动只解一次。
const LONG_MP3_MIN_BYTES: usize = 150 * 1024;

/// 最近解过的短音效,最近用过的在前。除了常驻和可叠放的那几十个,游戏换播另一个音效时会把前一个
/// 卸掉(-[GameSoundManager playSoundByName:groupId:isCache:loop:]@0x1576c),下次再播又从文件加载。
/// 点东西、开仓库、种菜来回换着来,就每点一下重解一遍。
static RECENT_EFFECTS: Mutex<VecDeque<RecentEffect>> = Mutex::new(VecDeque::new());
/// 解出来的 PCM 合计最多留这么多字节,约合 16 个音效。
const RECENT_EFFECTS_MAX_BYTES: usize = 4 * 1024 * 1024;

struct RecentEffect {
    /// 整个压缩文件。逐字节相同才算同一个音效。
    file: Vec<u8>,
    pcm: Arc<Vec<u8>>,
    sample_rate: u32,
    channels: u32,
}

/// PCM data decoded from an miscellaneous format file.
pub struct SymphoniaDecodedToPcm {
    /// 16-bit little-endian PCM samples, grouped in frames (one sample per
    /// channel in each frame).
    pcm: Pcm,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u32,
}

enum Pcm {
    Complete(Arc<Vec<u8>>),
    Streaming(Arc<StreamingPcm>),
}

impl SymphoniaDecodedToPcm {
    /// Total size of the PCM data in bytes.
    pub fn byte_count(&self) -> u64 {
        let byte_count = match self.pcm {
            Pcm::Complete(ref bytes) => bytes.len(),
            Pcm::Streaming(ref streaming) => streaming.byte_count,
        };
        byte_count as u64
    }

    /// Read `buffer.len()` bytes of PCM data (or up to the end) from byte
    /// offset `offset`. Returns the number of bytes read.
    pub fn read_bytes(&self, offset: u64, buffer: &mut [u8]) -> Result<usize, ()> {
        let offset = usize::try_from(offset).map_err(|_| ())?;
        match self.pcm {
            Pcm::Complete(ref bytes) => {
                let bytes = bytes.get(offset..).ok_or(())?;
                let bytes_to_read = buffer.len().min(bytes.len());
                buffer[..bytes_to_read].copy_from_slice(&bytes[..bytes_to_read]);
                Ok(bytes_to_read)
            }
            Pcm::Streaming(ref streaming) => streaming.read_bytes(offset, buffer),
        }
    }
}

/// 后台线程一段一段往后接的 PCM(见 [decode_long_mp3])。读到还没解出来的地方就等它解到。
struct StreamingPcm {
    /// 全部解完时的字节数,按数据包头算出来的,一开始就准确。
    byte_count: usize,
    bytes: Mutex<Vec<u8>>,
    /// `bytes` 变长时唤醒。
    progress: Condvar,
}

impl StreamingPcm {
    fn lock(&self) -> MutexGuard<'_, Vec<u8>> {
        self.bytes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_bytes(&self, offset: usize, buffer: &mut [u8]) -> Result<usize, ()> {
        let bytes_to_read = buffer
            .len()
            .min(self.byte_count.checked_sub(offset).ok_or(())?);
        let end = offset + bytes_to_read;
        let bytes = self
            .progress
            .wait_while(self.lock(), |bytes| bytes.len() < end)
            .unwrap_or_else(PoisonError::into_inner);
        buffer[..bytes_to_read].copy_from_slice(&bytes[offset..end]);
        Ok(bytes_to_read)
    }
}

/// 后台线程不管怎么退出(解完、尾部坏掉、崩溃),都用静音补满 [StreamingPcm::byte_count] 并唤醒,
/// 等数据的主线程才不会一直等下去。
struct FillOnDrop(Weak<StreamingPcm>);
impl Drop for FillOnDrop {
    fn drop(&mut self) {
        if let Some(streaming) = self.0.upgrade() {
            streaming.lock().resize(streaming.byte_count, 0);
            streaming.progress.notify_all();
        }
    }
}

/// 逐包解码,每次往后解一段。
struct Mp3PacketDecoder {
    decoder: Box<dyn AudioDecoder>,
    packets: std::vec::IntoIter<Packet>,
    audio_spec: Option<AudioSpec>,
    packet_pcm: Vec<u8>,
}

impl Mp3PacketDecoder {
    /// 往 `out` 后面接至少 `min_bytes` 字节。包用完或解不下去时提前结束,返回 `false`。
    fn decode_into(&mut self, out: &mut Vec<u8>, min_bytes: usize) -> bool {
        let target_len = out.len() + min_bytes;
        while out.len() < target_len {
            let Some(packet) = self.packets.next() else {
                return false;
            };
            let Ok(decoded_packet) = self.decoder.decode(&packet) else {
                return false;
            };
            let audio_spec = self
                .audio_spec
                .get_or_insert_with(|| decoded_packet.spec().clone());
            assert_eq!(audio_spec, decoded_packet.spec());

            self.packet_pcm.clear();
            decoded_packet.copy_bytes_to_vec_interleaved_as::<i16>(&mut self.packet_pcm);
            out.extend_from_slice(&self.packet_pcm);
        }
        true
    }

    /// 把剩下的包全部解完,接到 `streaming` 后面。
    fn decode_rest(mut self, streaming: Weak<StreamingPcm>, bytes_per_step: usize) {
        let streaming = FillOnDrop(streaming);
        let mut step = Vec::new();
        loop {
            step.clear();
            let more = self.decode_into(&mut step, bytes_per_step);
            let Some(streaming) = streaming.0.upgrade() else {
                return; // 播放器已经关掉文件,剩下的不用解了。
            };
            streaming.lock().extend_from_slice(&step);
            streaming.progress.notify_all();
            if !more {
                return;
            }
        }
    }
}

/// 裁掉编码器填充之后,一个 MP3 数据包解出多少帧。每个包固定是 1152 帧(MPEG-1)或 576 帧
/// (MPEG-2/2.5),版本写在帧头第二个字节里。symphonia 0.6.0 的 `packet.dur` 没有扣掉裁剪量,不能用。
fn mp3_packet_frames(packet: &Packet) -> usize {
    let is_mpeg1 = packet.data.get(1).is_some_and(|byte| byte & 0x18 == 0x18);
    let frames: u64 = if is_mpeg1 { 1152 } else { 576 };
    frames
        .saturating_sub(packet.trim_end.get())
        .saturating_sub(packet.trim_start.get()) as usize
}

/// 解背景音乐这类长 MP3。整首解完在手机上要零点几秒,换曲时画面会卡住,所以这里只切出全部数据包
/// (顺便算出准确的总长度)、解好开头 1.5 秒(播放器开播就要装满 3 个 0.5 秒的缓冲),剩下的交给
/// 后台线程。解码顺序和出错时的处理跟 [decode_symphonia_to_pcm] 一样。
fn decode_long_mp3(
    mut reader: Box<dyn FormatReader + '_>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
) -> Result<SymphoniaDecodedToPcm, ()> {
    let mut packets = Vec::new();
    let mut frame_count = 0;
    loop {
        match reader.next_packet() {
            Ok(Some(packet)) => {
                if packet.track_id == track_id {
                    frame_count += mp3_packet_frames(&packet);
                    packets.push(packet);
                }
            }
            Ok(None) | Err(symphonia::core::errors::Error::IoError(_)) => break,
            Err(_) => return Err(()),
        }
    }

    let mut decoder = Mp3PacketDecoder {
        decoder,
        packets: packets.into_iter(),
        audio_spec: None,
        packet_pcm: Vec::new(),
    };
    let mut bytes = Vec::new();
    // 解出第一个包才知道采样率和声道数。
    let mut more = decoder.decode_into(&mut bytes, 1);
    let audio_spec = decoder.audio_spec.clone().ok_or(())?;
    let sample_rate = audio_spec.rate();
    let channels = audio_spec.channels().count();
    let bytes_per_frame = channels * 2;
    let bytes_per_second = sample_rate as usize * bytes_per_frame;
    let byte_count = frame_count * bytes_per_frame;

    bytes.reserve_exact(byte_count.saturating_sub(bytes.len()));
    if more {
        more = decoder.decode_into(&mut bytes, bytes_per_second * 3 / 2);
    }

    let pcm = if more {
        let streaming = Arc::new(StreamingPcm {
            byte_count,
            bytes: Mutex::new(bytes),
            progress: Condvar::new(),
        });
        let bytes_per_step = bytes_per_second / 2;
        // 线程起来了再把解码器交过去:万一起不来,解码器还在手上,就地解完。
        let (sender, receiver) = mpsc::channel::<(Mp3PacketDecoder, Weak<StreamingPcm>)>();
        let worker = std::thread::Builder::new()
            .name("mole-bgm-decode".to_string())
            .spawn(move || {
                if let Ok((decoder, streaming)) = receiver.recv() {
                    decoder.decode_rest(streaming, bytes_per_step);
                }
            });
        if worker.is_ok() {
            let _ = sender.send((decoder, Arc::downgrade(&streaming)));
        } else {
            decoder.decode_rest(Arc::downgrade(&streaming), bytes_per_step);
        }
        Pcm::Streaming(streaming)
    } else {
        Pcm::Complete(Arc::new(bytes))
    };
    Ok(SymphoniaDecodedToPcm {
        pcm,
        sample_rate,
        channels: channels.try_into().unwrap(),
    })
}

pub fn decode_symphonia_to_pcm(file: Cursor<Vec<u8>>) -> Result<SymphoniaDecodedToPcm, ()> {
    if file.get_ref().len() >= LONG_MP3_MIN_BYTES {
        return decode_with_long_mp3_min_bytes(file, LONG_MP3_MIN_BYTES);
    }
    if let Some(decoded) = find_recent_effect(file.get_ref()) {
        return Ok(decoded);
    }
    let file_bytes = file.get_ref().clone();
    let decoded = decode_with_long_mp3_min_bytes(file, LONG_MP3_MIN_BYTES)?;
    if let Pcm::Complete(ref pcm) = decoded.pcm {
        remember_effect(RecentEffect {
            file: file_bytes,
            pcm: Arc::clone(pcm),
            sample_rate: decoded.sample_rate,
            channels: decoded.channels,
        });
    }
    Ok(decoded)
}

fn lock_recent_effects() -> MutexGuard<'static, VecDeque<RecentEffect>> {
    RECENT_EFFECTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn find_recent_effect(file: &[u8]) -> Option<SymphoniaDecodedToPcm> {
    let mut effects = lock_recent_effects();
    let index = effects.iter().position(|effect| effect.file == file)?;
    let effect = effects.remove(index)?;
    let decoded = SymphoniaDecodedToPcm {
        pcm: Pcm::Complete(Arc::clone(&effect.pcm)),
        sample_rate: effect.sample_rate,
        channels: effect.channels,
    };
    effects.push_front(effect);
    Some(decoded)
}

fn remember_effect(effect: RecentEffect) {
    let mut effects = lock_recent_effects();
    effects.push_front(effect);
    let mut kept_bytes = 0;
    effects.retain(|effect| {
        kept_bytes += effect.pcm.len();
        kept_bytes <= RECENT_EFFECTS_MAX_BYTES
    });
}

fn decode_with_long_mp3_min_bytes(
    file: Cursor<Vec<u8>>,
    long_mp3_min_bytes: usize,
) -> Result<SymphoniaDecodedToPcm, ()> {
    let file_len = file.get_ref().len();
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    // If this failed, the container format is not supported.
    let mut probed = symphonia::default::get_probe()
        .probe(
            &Default::default(),
            mss,
            Default::default(),
            Default::default(),
        )
        .map_err(|_| ())?;

    let track = probed
        .tracks()
        .iter()
        .find(|t| {
            if let Some(codec_params) = &t.codec_params {
                if let Some(audio_codec_params) = codec_params.audio() {
                    audio_codec_params.codec == CODEC_ID_AAC
                        || audio_codec_params.codec == CODEC_ID_ADPCM_IMA_WAV
                        || audio_codec_params.codec == CODEC_ID_ADPCM_IMA_QT
                        || audio_codec_params.codec == CODEC_ID_ALAC
                        || audio_codec_params.codec == CODEC_ID_MP3
                        || audio_codec_params.codec == CODEC_ID_PCM_S16LE
                } else {
                    false
                }
            } else {
                false
            }
        })
        .ok_or(())?;
    let track_id = track.id;

    // Not sure why this would fail, maybe an unusual AAC track.
    let audio_codec_params = track.codec_params.as_ref().unwrap().audio().unwrap();
    let is_long_mp3 = audio_codec_params.codec == CODEC_ID_MP3 && file_len >= long_mp3_min_bytes;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_codec_params, &Default::default())
        .map_err(|_| ())?;

    if is_long_mp3 {
        return decode_long_mp3(probed, decoder, track_id);
    }

    let mut out_pcm = Vec::<u8>::new();
    let mut audio_spec: Option<AudioSpec> = None;
    {
        let mut tmp_raw_s16_buf: Option<Vec<u8>> = None;
        loop {
            let packet = match probed.next_packet() {
                Ok(packet) => match packet {
                    Some(packet) => packet,
                    // "If Ok(None) is returned, the media has ended and
                    // no more packets will be produced until the reader
                    // is seeked to a new position."
                    None => break,
                },
                // Assume I/O errors can only mean end-of-file, because the
                // entire file is in-memory.
                Err(symphonia::core::errors::Error::IoError(_)) => break,
                Err(_) => return Err(()),
            };

            if packet.track_id != track_id {
                continue;
            }
            let Ok(decoded_packet) = decoder.decode(&packet) else {
                break;
            };

            // For some reason, the "audio spec" (number of channels etc)
            // is reported per-packet? This is weird because it must be the same
            // for all of them.
            let audio_spec = audio_spec.get_or_insert_with(|| decoded_packet.spec().clone());
            assert_eq!(audio_spec, decoded_packet.spec());

            // Note that this assumes every packet's buffer's capacity is the
            // same, which is a dubious assumption, but Symphonia's own example
            // code does it, so maybe it's fine?
            let tmp_raw_s16_buf = tmp_raw_s16_buf
                .get_or_insert_with(|| Vec::with_capacity(decoded_packet.capacity()));
            tmp_raw_s16_buf.clear();
            decoded_packet.copy_bytes_to_vec_interleaved_as::<i16>(tmp_raw_s16_buf);

            out_pcm.extend_from_slice(tmp_raw_s16_buf);
        }
    }
    let audio_spec = audio_spec.ok_or(())?;
    Ok(SymphoniaDecodedToPcm {
        pcm: Pcm::Complete(Arc::new(out_pcm)),
        sample_rate: audio_spec.rate(),
        channels: audio_spec.channels().count().try_into().unwrap(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 后台解码必须和一次解完逐字节相同。用环境变量 `MOLE_TEST_MP3_DIR` 指到游戏的音乐目录
    /// (MoleWorld.app 根目录,里面有 432 个 MP3);没设就跳过。
    #[test]
    fn long_mp3_decodes_to_the_same_pcm() {
        let Some(dir) = std::env::var_os("MOLE_TEST_MP3_DIR") else {
            return;
        };
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension() != Some("mp3".as_ref()) {
                continue;
            }
            let file = std::fs::read(&path).unwrap();
            let whole = decode_with_long_mp3_min_bytes(Cursor::new(file.clone()), usize::MAX);
            let long = decode_with_long_mp3_min_bytes(Cursor::new(file), 0);
            let (Ok(whole), Ok(long)) = (whole, long) else {
                panic!("{path:?}");
            };
            assert_eq!(whole.sample_rate, long.sample_rate, "{path:?}");
            assert_eq!(whole.channels, long.channels, "{path:?}");
            assert_eq!(whole.byte_count(), long.byte_count(), "{path:?}");

            let mut whole_bytes = vec![0; whole.byte_count() as usize];
            let mut long_bytes = whole_bytes.clone();
            assert_eq!(whole.read_bytes(0, &mut whole_bytes), Ok(whole_bytes.len()));
            // 像播放器那样每次读 0.5 秒。
            let mut offset = 0;
            for chunk in long_bytes.chunks_mut(44100 * 2) {
                assert_eq!(long.read_bytes(offset, chunk), Ok(chunk.len()), "{path:?}");
                offset += chunk.len() as u64;
            }
            assert!(whole_bytes == long_bytes, "{path:?}");
            assert_eq!(long.read_bytes(offset, &mut [0; 4]), Ok(0), "{path:?}");
            checked += 1;
        }
        assert!(checked > 0);
    }
}
