//! Independent software readback of a synthetic marker inside an owned viewer.
//! The test saves marker IDs and monotonic times, never pixels.
use std::time::{Duration, Instant};
use windows::{
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIDevice},
        },
        System::{
            Performance::*,
            WinRT::{Direct3D11::*, Graphics::Capture::IGraphicsCaptureItemInterop, *},
        },
    },
    core::{Interface, factory},
};

pub(super) type Observation = (Option<u64>, i64, i64);

struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}

pub(super) fn ticks() -> i64 {
    let frequency = *std::sync::OnceLock::get_or_init(&FREQUENCY, || {
        let mut f = 0;
        unsafe { QueryPerformanceFrequency(&mut f).unwrap() };
        f
    });
    let mut t = 0;
    unsafe { QueryPerformanceCounter(&mut t).unwrap() };
    (i128::from(t) * 10_000_000 / i128::from(frequency)) as i64
}
static FREQUENCY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
pub(super) struct MarkerObserver {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    // Release all WinRT/D3D interfaces before uninitializing this apartment.
    _com: Com,
}
impl MarkerObserver {
    pub(super) fn open(raw: isize) -> windows::core::Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        let com = Com;
        let factory: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()?;
        let item: GraphicsCaptureItem = unsafe { factory.CreateForWindow(HWND(raw as _))? };
        let mut dev = None;
        let mut ctx = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
        }
        let device = dev.unwrap();
        let context = ctx.unwrap();
        // CreateFreeThreaded and the observer's copy/readback share this native
        // device. Protect its immediate context just as the production device
        // does, rather than racing compositor work against Map/Copy calls.
        let multithread: ID3D11Multithread = context.cast()?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
        let dxgi: IDXGIDevice = device.cast()?;
        let projected: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &projected,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            3,
            item.Size()?,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        let mut staging = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 33,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        session.StartCapture()?;
        Ok(Self {
            _com: com,
            session,
            pool,
            context,
            staging: staging.unwrap(),
        })
    }
    pub(super) fn observe(&self, duration: Duration) -> (Vec<Observation>, u64) {
        let started = Instant::now();
        let mut frames = Vec::new();
        let mut no_frame = 0;
        while started.elapsed() < duration {
            if let Ok(frame) = self.pool.TryGetNextFrame() {
                let stamp = frame.SystemRelativeTime().unwrap().Duration;
                let size = frame.ContentSize().unwrap();
                if size.Width < 34 || size.Height < 2 {
                    frame.Close().unwrap();
                    continue;
                }
                let x = size.Width as u32 / 2;
                let y = size.Height as u32 / 2;
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface().unwrap().cast().unwrap();
                let texture: ID3D11Texture2D = unsafe { access.GetInterface().unwrap() };
                let region = D3D11_BOX {
                    left: x - 16,
                    top: y,
                    front: 0,
                    right: x + 17,
                    bottom: y + 1,
                    back: 1,
                };
                let mut map = Default::default();
                let code = unsafe {
                    self.context.CopySubresourceRegion(
                        &self.staging,
                        0,
                        0,
                        0,
                        0,
                        &texture,
                        0,
                        Some(&region),
                    );
                    self.context
                        .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                        .unwrap();
                    let ptr = map.pData.cast::<u8>();
                    let decode = |offset: usize| -> Option<u64> {
                        let mut value = 0;
                        for (n, channel) in [2usize, 1, 0].into_iter().enumerate() {
                            let v = *ptr.add(offset + channel) as i32;
                            let lo = (v / 64).clamp(0, 3);
                            if (v - (32 + 64 * lo)).abs() > 24 {
                                return None;
                            }
                            value |= (lo as u64) << (2 * n);
                        }
                        Some(value)
                    };
                    let result = decode(0).zip(decode(32 * 4)).map(|(lo, hi)| lo | (hi << 6));
                    self.context.Unmap(&self.staging, 0);
                    result
                };
                frames.push((code, stamp, ticks()));
                frame.Close().unwrap();
            } else {
                no_frame += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        (frames, no_frame)
    }
}
impl Drop for MarkerObserver {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub(super) fn stats(source: &[(u64, i64)], observed: &[Observation]) -> serde_json::Value {
    fn quantile(sample: &mut [i64], percent: usize) -> Option<f64> {
        if sample.is_empty() {
            return None;
        }
        let rank = (sample.len() * percent).div_ceil(100) - 1;
        Some(*sample.select_nth_unstable(rank).1 as f64 / 10_000.0)
    }

    let mut present = Vec::new();
    let mut matched = Vec::new();
    let mut last = 0;
    let mut repeated = 0;
    let mut unrecognized = 0;
    let mut out_of_order = 0;
    for &(id, _, received) in observed {
        let Some(id) = id else {
            unrecognized += 1;
            continue;
        };
        if id == last {
            repeated += 1;
        } else if id < last {
            out_of_order += 1;
        } else if let Some((_, painted)) = source.iter().find(|&&(seq, _)| seq == id)
            && received >= *painted
        {
            present.push(received);
            matched.push(received - painted);
            last = id;
        }
    }
    let mut gaps: Vec<_> = present.windows(2).map(|w| w[1] - w[0]).collect();
    let min_full_second = present.first().and_then(|&first| {
        let duration = (present.last()? - first) / 10_000_000;
        (0..duration)
            .map(|i| {
                let start = first + i * 10_000_000;
                present
                    .iter()
                    .filter(|&&t| (start..start + 10_000_000).contains(&t))
                    .count()
            })
            .min()
    });
    let fps = present
        .first()
        .zip(present.last())
        .filter(|(first, last)| first < last)
        .map(|(first, last)| (present.len() - 1) as f64 * 10_000_000.0 / (last - first) as f64);
    serde_json::json!({
        "software_observer_samples": observed.len(),
        "distinct_matched_pictures": present.len(),
        "unrecognized_samples":unrecognized,
        "repeat_observations":repeated,
        "out_of_order_observations":out_of_order,
        "distinct_fps":fps,
        "min_pictures_complete_second":min_full_second,
        "frame_gap_ms": { "p50":quantile(&mut gaps,50), "p95":quantile(&mut gaps,95), "p99":quantile(&mut gaps,99), "max":quantile(&mut gaps,100) },
        "paint_to_observer_ms": { "p50":quantile(&mut matched,50), "p95":quantile(&mut matched,95), "p99":quantile(&mut matched,99), "max":quantile(&mut matched,100) },
    })
}
