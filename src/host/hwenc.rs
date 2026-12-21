//! Hardware H.264 encoder: GPU BGRA -> NV12 (D3D11 video processor) -> Media Foundation
//! hardware MFT (AMD AMF / NVENC / Quick Sync). Frames never touch the CPU.
use anyhow::{Context, Result, bail};
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

const RING: usize = 4;

pub struct HwEncoder {
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: ICodecAPI,
    out_provides_samples: bool,
    out_size: u32,
    // video processor (BGRA -> NV12)
    vctx: ID3D11VideoContext,
    vdev: ID3D11VideoDevice,
    enumr: ID3D11VideoProcessorEnumerator,
    proc: ID3D11VideoProcessor,
    nv12: Vec<ID3D11Texture2D>,
    out_views: Vec<ID3D11VideoProcessorOutputView>,
    next: usize,
    samples: Vec<IMFSample>,
    in_view: Option<(usize, ID3D11VideoProcessorInputView)>,
    width: u32,
    height: u32,
    frame_100ns: i64,
    time: i64,
    need_input: u32,
    out: Vec<u8>,
    pub t: [std::time::Duration; 3],
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

fn var_u32(v: u32) -> VARIANT {
    VARIANT::from(v)
}

impl HwEncoder {
    pub fn new(device: &ID3D11Device, width: u32, height: u32, fps: u32, kbps: u32) -> Result<Self> {
        unsafe {
            // Multithread safety: MFT worker threads share the device.
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup")?;

            let mut token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.context("no DXGI device manager")?;
            mgr.ResetDevice(device, token)?;

            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut list,
                &mut count,
            )?;
            if count == 0 || list.is_null() {
                bail!("no hardware H.264 encoder");
            }
            let acts = std::slice::from_raw_parts(list, count as usize);
            let mut mft: Option<IMFTransform> = None;
            for a in acts.iter().flatten() {
                if let Ok(t) = a.ActivateObject::<IMFTransform>() {
                    mft = Some(t);
                    break;
                }
            }
            windows::Win32::System::Com::CoTaskMemFree(Some(list as *const _));
            let mft = mft.context("hardware MFT activation failed")?;

            let attrs = mft.GetAttributes()?;
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize).context("SET_D3D_MANAGER")?;

            // Rate control etc. before the types.
            let codec: ICodecAPI = mft.cast()?;
            let set = |api: &GUID, v: u32| {
                let _ = codec.SetValue(api, &var_u32(v));
            };
            set(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_LowDelayVBR.0 as u32);
            set(&CODECAPI_AVEncCommonMeanBitRate, kbps * 1000);
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            set(&CODECAPI_AVEncMPVGOPSize, fps * 30);
            set(&CODECAPI_AVEncVideoMaxNumRefFrame, 1);
            // (AVLowLatencyMode / AVEncCommonLowLatency measured slower on AMD: left unset)

            let mk_type = |subtype: GUID, with_bitrate: bool| -> Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                if with_bitrate {
                    t.SetUINT32(&MF_MT_AVG_BITRATE, kbps * 1000)?;
                    t.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
                } else {
                    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                }
                Ok(t)
            };
            mft.SetOutputType(0, &mk_type(MFVideoFormat_H264, true)?, 0).context("SetOutputType")?;
            mft.SetInputType(0, &mk_type(MFVideoFormat_NV12, false)?, 0).context("SetInputType")?;

            let info = mft.GetOutputStreamInfo(0)?;
            let out_provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            let out_size = info.cbSize.max(1 << 20);

            mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let events: IMFMediaEventGenerator = mft.cast().context("encoder is not async")?;

            // Video processor.
            let vdev: ID3D11VideoDevice = device.cast()?;
            let ctx = device.GetImmediateContext()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;
            let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumr = vdev.CreateVideoProcessorEnumerator(&cd)?;
            let proc = vdev.CreateVideoProcessor(&enumr, 0)?;
            // Input: full-range RGB. Output: BT.601 limited YCbCr (what the client decoder assumes).
            // bits: 0 usage, 1 RGB_Range(0=full), 2 YCbCr_Matrix(0=601), 3 xvYCC, 4-5 Nominal_Range(1=16-235)
            vctx.VideoProcessorSetStreamColorSpace(&proc, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
            vctx.VideoProcessorSetOutputColorSpace(&proc, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 });

            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let (mut nv12, mut out_views) = (Vec::new(), Vec::new());
            for _ in 0..RING {
                let mut t: Option<ID3D11Texture2D> = None;
                device.CreateTexture2D(&desc, None, Some(&mut t))?;
                let t = t.context("NV12 texture")?;
                let vd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut v: Option<ID3D11VideoProcessorOutputView> = None;
                vdev.CreateVideoProcessorOutputView(&t, &enumr, &vd, Some(&mut v))?;
                out_views.push(v.context("output view")?);
                nv12.push(t);
            }

            Ok(Self {
                mft,
                events,
                codec,
                out_provides_samples,
                out_size,
                vctx,
                vdev,
                enumr,
                proc,
                nv12,
                out_views,
                next: 0,
                samples: Vec::new(),
                in_view: None,
                width,
                height,
                frame_100ns: 10_000_000 / fps as i64,
                time: 0,
                need_input: 0,
                t: [std::time::Duration::ZERO; 3],
                out: Vec::with_capacity(1 << 20),
            })
        }
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        unsafe {
            let _ = self.codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(kbps * 1000));
        }
    }

    pub fn force_keyframe(&mut self) {
        unsafe {
            let _ = self.codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1));
        }
    }

    /// Encodes one BGRA GPU texture. Returns (annex-b bytes, is_keyframe).
    pub fn encode(&mut self, bgra: &ID3D11Texture2D) -> Result<(&[u8], bool)> {
        unsafe {
            let idx = self.next;
            self.next = (self.next + 1) % RING;

            // Color convert on the GPU.
            let vd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                },
            };
            let key = bgra.as_raw() as usize;
            if self.in_view.as_ref().is_none_or(|(k, _)| *k != key) {
                let mut inv: Option<ID3D11VideoProcessorInputView> = None;
                self.vdev.CreateVideoProcessorInputView(bgra, &self.enumr, &vd, Some(&mut inv)).context("InputView")?;
                self.in_view = inv.map(|v| (key, v));
            }
            let inv = self.in_view.as_ref().map(|(_, v)| v.clone());
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(inv),
                ..Default::default()
            };
            let t0 = std::time::Instant::now();
            let blt = self.vctx.VideoProcessorBlt(&self.proc, &self.out_views[idx], 0, std::slice::from_ref(&stream));
            // Release the reference held by the stream struct.
            let mut stream = stream;
            ManuallyDrop::drop(&mut stream.pInputSurface);
            blt.context("VideoProcessorBlt")?;

            let t1 = std::time::Instant::now();
            // Wait until the encoder wants input.
            while self.need_input == 0 {
                self.pump(true)?;
            }
            self.need_input -= 1;

            if self.samples.len() <= idx {
                let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &self.nv12[idx], 0, false).context("SurfaceBuffer")?;
                buf.SetCurrentLength(self.width * self.height * 3 / 2).context("SetCurrentLength")?;
                let s = MFCreateSample()?;
                s.AddBuffer(&buf)?;
                self.samples.push(s);
            }
            let sample = self.samples[idx].clone();
            sample.SetSampleTime(self.time)?;
            sample.SetSampleDuration(self.frame_100ns)?;
            self.time += self.frame_100ns;
            self.mft.ProcessInput(0, &sample, 0).context("ProcessInput")?;

            let t3 = std::time::Instant::now();
            // Wait for the matching output (no B-frames, no lookahead: one in, one out).
            self.out.clear();
            loop {
                if self.pump(true)? {
                    break;
                }
            }
            let t4 = std::time::Instant::now();
            self.t[0] += t1 - t0;
            self.t[1] += t3 - t1;
            self.t[2] += t4 - t3;
        }
        strip_filler(&mut self.out);
        let key = has_idr(&self.out);
        Ok((&self.out, key))
    }

    /// Handles one MFT event. Returns true when an output frame was produced into `self.out`.
    fn pump(&mut self, wait: bool) -> Result<bool> {
        unsafe {
            let flags = if wait { MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0) } else { MF_EVENT_FLAG_NO_WAIT };
            let ev = self.events.GetEvent(flags).context("GetEvent")?;
            let ty = ev.GetType()?;
            if ty == METransformNeedInput.0 as u32 {
                self.need_input += 1;
                return Ok(false);
            }
            if ty == METransformHaveOutput.0 as u32 {
                let mut data = [MFT_OUTPUT_DATA_BUFFER::default()];
                if !self.out_provides_samples {
                    let s = MFCreateSample()?;
                    let b = MFCreateMemoryBuffer(self.out_size)?;
                    s.AddBuffer(&b)?;
                    data[0].pSample = ManuallyDrop::new(Some(s));
                }
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut data, &mut status);
                let sample = ManuallyDrop::into_inner(std::mem::take(&mut data[0].pSample));
                let _ = ManuallyDrop::into_inner(std::mem::take(&mut data[0].pEvents));
                r.context("ProcessOutput")?;
                let Some(sample) = sample else { return Ok(false) };
                let buf = sample.ConvertToContiguousBuffer()?;
                let (mut p, mut max, mut len) = (std::ptr::null_mut(), 0u32, 0u32);
                buf.Lock(&mut p, Some(&mut max), Some(&mut len))?;
                self.out.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
                buf.Unlock()?;
                return Ok(true);
            }
            Ok(false)
        }
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
    }
}

/// Removes filler-data NAL units (type 12): CBR padding the network does not need.
fn strip_filler(d: &mut Vec<u8>) {
    let starts: Vec<usize> = (0..d.len().saturating_sub(3)).filter(|&i| d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1).collect();
    if !starts.iter().any(|&s| matches!(d[s + 3] & 0x1f, 9 | 12)) {
        return;
    }
    let mut out = Vec::with_capacity(d.len());
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(d.len());
        if !matches!(d[s + 3] & 0x1f, 9 | 12) {
            // keep the leading zero of a 4-byte start code with its NAL
            let from = if s > 0 && d[s - 1] == 0 && n == 0 { s - 1 } else { s };
            out.extend_from_slice(&d[from..end]);
        }
    }
    *d = out;
}

/// True if the Annex-B stream contains an IDR slice (NAL type 5).
fn has_idr(d: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            if d[i + 3] & 0x1f == 5 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}
