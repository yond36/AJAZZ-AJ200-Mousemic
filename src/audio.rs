//! 音频输出: cpal/WASAPI 把解码出的 16k mono i16 PCM 输出到虚拟声卡 (如 VB-CABLE)。
//!
//! 关键点: 鼠标输出固定 16kHz, 而虚拟声卡通常只接受 44.1k/48k。cpal 不会自动重采样,
//! 故这里内置一个轻量线性重采样器 (对语音带宽足够, 无需 sinc)。输出设备选 "play" 时用
//! 系统默认输出 (扬声器试听), "cable" 时按名称匹配虚拟声卡输入 (如 "CABLE Input")。
//!
//! 输出缓冲统一用 f32: WASAPI 共享模式的默认混合格式是 float32, 用 f32 比 i16 兼容性更好,
//! 内部 PCM 队列仍为 i16 (来自 mSBC 解码), 回调里再转 f32。

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, SampleRate, Stream, StreamConfig};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const BUFFER_FRAMES: usize = 960;
const MAX_PCM_SAMPLES: usize = 32_000; // 约 2 秒 @16k

// 必须看完所有候选，后面的完整名称可能比前面的子串匹配更准确。
fn select_output<T>(
    name: &str,
    devices: impl IntoIterator<Item = (String, T)>,
) -> anyhow::Result<(String, T)> {
    if name.trim().is_empty() {
        return Err(anyhow!("输出设备名称不能为空"));
    }
    let lower = name.to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    for (candidate, device) in devices {
        if candidate.eq_ignore_ascii_case(name) {
            exact.push((candidate, device));
        } else if candidate.to_ascii_lowercase().contains(&lower) {
            partial.push((candidate, device));
        }
    }
    let mut matches = if exact.is_empty() { partial } else { exact };
    match matches.len() {
        0 => Err(anyhow!(
            "找不到输出设备 '{}' (请在界面中刷新音频设备列表)",
            name
        )),
        1 => Ok(matches.pop().unwrap()),
        _ => {
            let names: Vec<_> = matches.iter().map(|(n, _)| n.as_str()).collect();
            Err(anyhow!(
                "输出设备 '{}' 匹配不唯一 ({}), 请使用唯一的完整设备名",
                name,
                names.join("、")
            ))
        }
    }
}

/// 一阶线性重采样器 (带 1 样本预读), 输入率 -> 输出率。
///
/// 设计: `pos` 记录"当前输出样本对应的输入浮点位置", 每产出一个输出样本推进 `step`
/// (= in_rate/out_rate) 个输入位置; 跨过整数边界时从 `src` 拉取下一个输入样本。输入
/// 不足 (src 返回 None) 时补 0, 表现为静音, 不会因断流而崩溃。
struct LinearResampler {
    step: f64,
    pos: f64,
    idx: u64,
    cur: f64,
    nxt: f64,
    primed: bool,
}

impl LinearResampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        LinearResampler {
            step: in_rate as f64 / out_rate as f64,
            pos: 0.0,
            idx: 0,
            cur: 0.0,
            nxt: 0.0,
            primed: false,
        }
    }

    /// `src` 在需要下一个输入样本时被调用, 返回 None 表示输入已枯竭 (补静音)。
    fn process(&mut self, mut src: impl FnMut() -> Option<f64>, out: &mut [f64]) {
        // 预热预读样本: 否则首个输出样本恒为 0 (nxt 从 0 开始), 造成起点毛刺。
        if !self.primed {
            self.nxt = src().unwrap_or(0.0);
            self.primed = true;
        }
        for sample in out {
            self.pos += self.step;
            while self.pos >= (self.idx + 1) as f64 {
                self.idx += 1;
                self.cur = self.nxt;
                self.nxt = src().unwrap_or(0.0);
            }
            let frac = self.pos - self.idx as f64;
            *sample = self.cur * (1.0 - frac) + self.nxt * frac;
        }
    }
}

struct AudioState {
    pcm_in: Mutex<VecDeque<i16>>, // 桥接侧写入的 16k mono 输入
    callback_count: AtomicUsize,
    pending_error: Mutex<Option<cpal::StreamError>>,
}

impl AudioState {
    fn new() -> Self {
        Self {
            pcm_in: Mutex::new(VecDeque::with_capacity(MAX_PCM_SAMPLES)),
            callback_count: AtomicUsize::new(0),
            pending_error: Mutex::new(None),
        }
    }

    fn record_error(&self, error: cpal::StreamError) {
        // 后续错误可能只是首个故障的结果，保留首个未读错误。
        self.pending_error.lock().unwrap().get_or_insert(error);
    }

    fn take_error(&self) -> Option<String> {
        let error = self.pending_error.lock().unwrap().take()?;
        Some(format!("音频输出流错误: {error}"))
    }
}

pub struct AudioOutput {
    #[allow(dead_code)]
    stream: Stream,
    state: Arc<AudioState>,
    device_name: String,
}

impl AudioOutput {
    /// 创建设备并启动输出流。
    /// `device_name`: None = 系统默认输出 (扬声器试听); Some("CABLE Input") = 匹配虚拟声卡。
    pub fn new(device_name: Option<&str>, in_rate: u32) -> anyhow::Result<Self> {
        let host = cpal::default_host();
        let (dev_name, device) = if let Some(name) = device_name {
            let devices = host
                .output_devices()
                .map_err(|e| anyhow!("枚举输出设备失败: {}", e))?
                .filter_map(|device| Some((device.name().ok()?, device)));
            select_output(name, devices)?
        } else {
            let device = host
                .default_output_device()
                .ok_or_else(|| anyhow!("没有默认输出设备"))?;
            let name = device.name().unwrap_or_else(|_| "<未知设备>".to_string());
            (name, device)
        };

        let default_cfg = device
            .default_output_config()
            .map_err(|e| anyhow!("获取设备默认配置失败: {}", e))?;
        let out_rate = default_cfg.sample_rate().0;
        // 用 20ms 定长缓冲 (960 frames @48kHz): 比 Default 回调频繁,
        // 避免 Default 的巨量缓冲导致"填充一次后长时间静音"。
        // 480 在部分机器 WASAPI 共享模式下会建流成功但不触发回调, 960 更稳。
        let config = StreamConfig {
            channels: default_cfg.channels(),
            sample_rate: SampleRate(out_rate),
            buffer_size: BufferSize::Fixed(BUFFER_FRAMES as u32),
        };

        let state = Arc::new(AudioState::new());
        let resampler = LinearResampler::new(in_rate, out_rate);

        // 用 DEVICE 默认格式构建流: Windows/WASAPI 绝大多数为 f32, 故统一走 f32 回调。
        let stream = if default_cfg.sample_format() == cpal::SampleFormat::F32 {
            Self::build::<f32>(&device, &config, state.clone(), resampler)?
        } else {
            // 极少数仅支持 i16 的设备: 退回 i16 回调。
            Self::build::<i16>(&device, &config, state.clone(), resampler)?
        };

        stream
            .play()
            .map_err(|e| anyhow!("启动输出流失败: {}", e))?;
        Ok(AudioOutput {
            stream,
            state,
            device_name: dev_name,
        })
    }

    /// 按样本类型构建输出流 (f32 / i16 两种路径, WASAPI 默认走 f32)。
    fn build<T>(
        device: &cpal::Device,
        config: &StreamConfig,
        state: Arc<AudioState>,
        mut resampler: LinearResampler,
    ) -> anyhow::Result<Stream>
    where
        T: cpal::Sample + cpal::SizedSample + cpal::FromSample<f32>,
    {
        let error_state = state.clone();
        let channels = config.channels as usize;
        // FnMut 独占重采样器和工作区，不与桥接线程共享。
        let mut scratch = [0.0; BUFFER_FRAMES];
        device
            .build_output_stream(
                config,
                move |data: &mut [T], _info: &cpal::OutputCallbackInfo| {
                    state.callback_count.fetch_add(1, Ordering::Relaxed);
                    Self::fill(data, channels, &state, &mut resampler, &mut scratch);
                },
                move |err| {
                    log::error!("音频输出流错误: {}", err);
                    error_state.record_error(err);
                },
                None,
            )
            .map_err(|e| {
                anyhow!(
                    "构建输出流失败: {} (设备可能不支持 {}Hz)",
                    e,
                    config.sample_rate.0
                )
            })
    }

    /// cpal 回调: 从输入队列取 16k mono 样本, 重采样后写入多声道缓冲。
    fn fill<T>(
        data: &mut [T],
        channels: usize,
        state: &AudioState,
        resampler: &mut LinearResampler,
        scratch: &mut [f64],
    ) where
        T: cpal::Sample + cpal::FromSample<f32>,
    {
        // 实际回调长度可能超过请求值。分块复用工作区，不在音频线程扩容。
        for block in data.chunks_mut(scratch.len() * channels) {
            let mono = &mut scratch[..block.len() / channels];
            {
                let mut pcm = state.pcm_in.lock().unwrap();
                resampler.process(|| pcm.pop_front().map(|s| s as f64 / 32768.0), mono);
            }
            // 释放队列锁后，每帧只转换一次归一化样本，再复制到各声道。
            for (frame, &sample) in block.chunks_exact_mut(channels).zip(mono.iter()) {
                frame.fill(T::from_sample(sample.clamp(-1.0, 1.0) as f32));
            }
        }
    }

    /// 桥接侧调用: 写入一批 16k mono i16 PCM。
    pub fn push_pcm(&self, samples: &[i16]) {
        let mut pcm = self.state.pcm_in.lock().unwrap();
        let available = MAX_PCM_SAMPLES - pcm.len();
        pcm.extend(samples.iter().take(available).copied());
    }

    /// 取走首个未读的 CPAL 运行时错误。桥接循环应在无 PCM 输入时也轮询，
    /// 收到 Some 后走正常停机清理流程。读取错误不会恢复输出流。
    pub fn take_error(&self) -> Option<String> {
        self.state.take_error()
    }

    /// 实际选用的输出设备名 (供 GUI/日志显示, 确认音频真的推到了预期设备)。
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// 诊断: (输入队列积压样本数, 音频回调被调用次数)。
    /// - 队列≈0 + 回调持续涨 → 消费正常(若仍无声则是设备/音量/监听问题)。
    /// - 队列涨满(≈32000) + 回调停 → 音频流卡死。
    /// - 队列在涨 + 回调快速涨 → 供给略快于消费(正常)。
    pub fn diagnostics(&self) -> (usize, usize) {
        (
            self.state.pcm_in.lock().unwrap().len(),
            self.state.callback_count.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(query: &str, names: &[&str]) -> anyhow::Result<usize> {
        let devices = names.iter().enumerate().map(|(i, n)| (n.to_string(), i));
        select_output(query, devices).map(|(_, i)| i)
    }

    #[test]
    fn exact_name_wins_even_after_multiple_partial_matches() {
        let names = ["CABLE Input A", "CABLE Input B", "CABLE Input"];
        assert_eq!(select("cable input", &names).unwrap(), 2);
        assert_eq!(select("input B", &names).unwrap(), 1);
    }

    #[test]
    fn ambiguous_or_missing_names_never_choose_an_output() {
        let names = ["CABLE Input A", "CABLE Input B"];
        let error = select("cable", &names).unwrap_err().to_string();
        assert!(error.contains("不唯一"));
        assert!(names.iter().all(|name| error.contains(*name)));
        assert!(select("CABLE", &["CABLE", "CABLE"]).is_err());
        assert!(select("speaker", &names).is_err());
        assert!(select("", &["CABLE"]).is_err());
        assert!(select("  ", &["CABLE  Input"]).is_err());
    }

    #[test]
    fn first_pending_stream_error_is_taken_once() {
        let state = AudioState::new();
        assert_eq!(state.take_error(), None);
        state.record_error(cpal::StreamError::DeviceNotAvailable);
        state.record_error(
            cpal::BackendSpecificError {
                description: "secondary".into(),
            }
            .into(),
        );
        let first = state.take_error().unwrap();
        assert!(first.contains(&cpal::StreamError::DeviceNotAvailable.to_string()));
        assert_eq!(state.take_error(), None);
        state.record_error(
            cpal::BackendSpecificError {
                description: "later".into(),
            }
            .into(),
        );
        assert!(state.take_error().unwrap().contains("later"));
    }

    #[test]
    fn f32_stereo_interpolates_across_blocks_and_fades_to_silence() {
        let state = AudioState::new();
        state.pcm_in.lock().unwrap().extend([16384, -16384]);
        let mut resampler = LinearResampler::new(16_000, 48_000);
        let mut out = [f32::NAN; 20];
        AudioOutput::fill(&mut out, 2, &state, &mut resampler, &mut [0.0; 4]);
        let expected = [
            1.0 / 6.0,
            1.0 / 3.0,
            0.5,
            1.0 / 6.0,
            -1.0 / 6.0,
            -0.5,
            -1.0 / 3.0,
            -1.0 / 6.0,
            0.0,
            0.0,
        ];
        for (frame, sample) in out.chunks_exact(2).zip(expected) {
            assert_eq!(frame[0], frame[1]);
            assert!((frame[0] - sample).abs() < 1e-6);
        }
    }

    #[test]
    fn i16_preserves_full_scale_and_lookahead_across_callbacks() {
        let state = AudioState::new();
        state
            .pcm_in
            .lock()
            .unwrap()
            .extend([i16::MIN, 0, i16::MAX, -123]);
        let mut resampler = LinearResampler::new(16_000, 16_000);
        let mut scratch = [0.0; 3];
        let mut out = [1i16; 5];
        AudioOutput::fill(&mut out[..2], 1, &state, &mut resampler, &mut scratch);
        AudioOutput::fill(&mut out[2..], 1, &state, &mut resampler, &mut scratch);
        assert_eq!(out, [i16::MIN, 0, i16::MAX, -123, 0]);
    }
}
