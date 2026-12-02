# Windows 捕获后端

生产捕获仅使用 Rust `windows` 原生绑定调用 Windows.Graphics.Capture（WGC）。已删除 Desktop Duplication 捕获实现；DXGI 保留设备、显示器、适配器和 D3D11 基础设施职责。旧 DDA 的一次真实初帧结果保存在 [性能基线](benchmarks/dxgi-desktop-baseline.json)，不保留第二套捕获后端。

WGC 使用通用 Windows/D3D11 接口，不依赖 NVIDIA 专用采集实现；AMD、Intel 沿用同一后端。适配器与硬件编解码支持仍以实际设备能力及验收为准。

## 所有权和线程

`WgcCapture`、帧、D3D11 immediate context 和 MF 变换在同一个捕获工作线程使用。`Rc` 生命周期约束阻止帧跨线程移动；WinRT MTA 初始化引用随最后一个本地捕获资源释放。窗口 UI 不拥有捕获状态。

原生 FreeThreaded 帧池有 3 个 GPU 缓冲，回调只做有界取帧、元数据提取和替换。唯一最新帧邮箱不排队保存历史画面；每次最多取帧池容量数量的帧，编码工作不在回调执行。邮箱互斥锁内不调用 WinRT Close、Recreate，也不执行 GPU 工作。

取帧与到帧回调重叠时保留待处理标记。否则事件可能恰好落在 TryGetNextFrame 返回空和取帧线程释放占用之间，被忽略后消费者却进入超时等待。消费者在锁内检查该标记再等待，回归测试覆盖这次交错；不靠增加无界轮询或扩大帧队列掩盖丢唤醒。

WinRT 静态工厂使用有作用域的原生接口。实测生成绑定的全局静态方法缓存会在最后一个 MTA 退出后留下失效工厂；第二个测试线程调用 IsSupported 时触发访问异常。工厂现在在已初始化的 apartment 内获取和释放；没有泄漏一个永久 MTA 或修改依赖源码来掩盖该问题。连续打开/关闭测试覆盖此路径。

`CaptureFrame` 持有原生 WGC 帧，编码前获取 GPU 读取租约，提交后插入 D3D11 event query。CPU 所有者和全部 GPU 读取都释放后才归还原生帧。完成查询保留 S_FALSE 的“尚未完成”语义，不能把成功 HRESULT 一概当作完成。3 个预分配 query 限制在途 GPU 读取，繁忙会返回 Backpressure。

编码直接使用 WGC 的 GPU 纹理，通过共享视频处理器完成必要的 BGRA→NV12/缩放。源纹理不具备视频处理输入所需绑定时才显式进行一次 GPU 复制，计数可观察；生产接口没有像素 CPU 回读或软件捕获降级。操作系统内部、跨显卡及显示合成的复制不计入该计数，也不宣称不存在。

## 捕获目标及变化

支持显示器和窗口，窗口标识核对 HWND 当前进程，关闭后不重新捕获其他进程复用的句柄。显示器几何使用 EnumDisplaySettingsW 的物理像素，不通过修改进程/线程 DPI 模式修补尺寸。

默认采用目标显示器所属适配器；也可以明确指定硬件适配器 LUID，不尝试 WARP。自动选择下窗口移至其他显卡时，返回 AdapterChanged，由会话流水线所有者统一重建捕获、编解码设备和媒体代次。后端不建立独立重连管理器。

ContentSize 变化返回 SizeChanged，旧帧代次立即失效，帧池暂停交付。会话所有者释放旧帧及 GPU 工作后调用 complete_reconfigure；资源未释放会返回 false，不强制回收。Recreate 后要求完整更新。实机发现内容尺寸可能先于底层纹理更新，这种裁切帧直接丢弃、计数并保留全量更新要求，避免读取越界或把缺失画面编码为完整新帧。内容小于纹理时，只使用 ContentSize 指定的有效区域；编码器核对帧的逻辑尺寸与处理器输入区域，允许原生纹理存在填充，不读取填充像素或为此增加复制。

最小化、桌面不可访问、目标关闭、适配器变化、设备/API 失败分别是显式事件或错误。最小化恢复后要求完整更新；设备失效需要会话流水线所有者协调重建。没有在后台绕过系统隐私/桌面权限，也没有第二套捕获器接管。安全桌面、显示器热插拔和运行中跨显卡移动尚需对应物理环境验收。

## 系统能力

窗口/显示器 interop 要求 Windows 10 1903 或更新版本；不支持时报告原生错误。扩展能力通过实际 session 接口 QueryInterface 检测，只有 E_NOINTERFACE 代表不支持，其他错误继续报告。

| 能力 | 支持时 | 不支持时 |
| --- | --- | --- |
| 光标控制 | IsCursorCaptureEnabled | 默认包含光标；请求排除时明确返回 Unsupported |
| 原生脏区域 | ReportOnly，读取 DirtyRegions | 每帧 Full，能力报告为 false |
| 原生帧率控制 | MinUpdateInterval | 最新帧邮箱按请求间隔交付，明确报告不具备原生降频能力 |

原生脏区域相对于连续捕获帧报告。被邮箱替换的帧仍合并其损伤范围；首次、恢复、缩放、裁切帧之后均为 Full，防止跳帧漏更新。过多区域合并为 Full，不将任意数量元数据传入下游。

目前 GPU 视频路径为 BGRA8 SDR / BT.709 H.264。HDR、AV1、光标像素形状传输及原生新版能力在本机未验证，不宣称已完成。

## 最新资源验收（2026-12-03）

原重复启停检查仍 **FAIL**：12 轮预热后句柄 435 → 460，没有放宽原 `+16` 上限。不使用 Foldvia 邮箱、帧租约或 GPU 完成队列的原生最小复现同样增长；统一 WinRT 生命周期和关闭后静置 60 秒未消除它。排除自产窗口、直接采集实际显示器也复现了增长。用户确认未开启 NVIDIA 叠加层，模块加载与命名对象关联不能证明具体原因。

`actual_wgc_attached_displays` 已独立执行，通过本机唯一 2560×1600 显示器的 GPU 帧尺寸检查，不读回桌面像素。原组合用例仍保留资源断言。最新日志、受控对照和外部验收方法统一见[工程整治验收](engineering-recovery.md)末节；下列早期句柄稳态样本不再代表当前资源验收通过。

## 历史硬件基准与计时口径

显式忽略测试位于 `platform/src/windows/capture/` 和 `desktop_check.rs`；需要交互式 Windows 桌面。测试只对自己的 D3D11 测试窗读回像素；显示器捕获不保存、读回或传出桌面画面。所有日志位于 `src/verification/hardware/`。

- `actual_wgc_window_lifecycle_and_quality`：已验证捕获像素、光标 API、持帧缩放保护、裁切帧、最小化恢复、30 fps 交付和窗口关闭。
- `actual_wgc_live_gpu_pipeline`：源窗口独立按 60 fps 绘制，120 个真实 WGC 帧经过 Intel 硬件 H.264 和 GPU 解码/BGRA；最后一轮约 60 fps、编解码/GPU 完成 P95 6.965 ms，额外输入 GPU 复制为 0。报告分别给出邮箱等待、编解码/GPU 完成及原生 compositor 时间戳差，不包含网络或最终显示 swapchain。早期夹具将源应用绘制串行放在上一帧解码后，导致人为源限速；更正夹具后保留原有 50 fps 门槛通过，失败日志保留。
- `actual_wgc_repeated_lifecycle_and_displays`：默认 12 轮，可通过 FOLDVIA_WGC_CYCLES 显式增加。早期 64 轮打开/缩放/持帧停止曾记录句柄 413/413/413/413/413；后续复测出现持续增长，以前述最新 FAIL 为准。早期覆盖本机唯一 2560×1600 显示器，不构成物理多屏验收。
- `actual_wgc_color_bar_quality`：真实 WGC 颜色条→6 Mbps 配置硬件 H.264→GPU 解码；显式使用原生较大帧池，验证 970×621 纹理中 938×589 的有效内容，经 938×588 编解码后比较自己窗口的 1,117,800 个 RGB 分量，PSNR 38.613 dB、MAE 0.673，门槛 32 dB/6。读回只用于该自有测试图，排除窗口边框，不代表文本、运动画面或 HDR 的完整质量验收。
- `actual_wgc_hardware_adapter_selection`：本机所有枚举硬件 LUID（Intel、NVIDIA RTX 3060 Laptop）分别捕获自己的窗口并核对像素。没有把显卡选择通过等同于所有显卡硬件编码已通过。
- `actual_desktop_capture_h264_gpu_roundtrip`：真实显示器初帧→1280×800 H.264→GPU 解码，旧 DDA 与 WGC 的结果均排除编解码器初始化。桌面内容及运行环境未固定，单次初帧不能证明延迟优劣。

SystemRelativeTime 使用 compositor QPC 时间戳；它可能对应即将呈现的帧。基准保留有符号的时间差，不让负值回绕成巨大延迟或静默归零。持续测试和初帧测试口径分别保存。

原生契约参考：[Microsoft 屏幕捕获文档](https://learn.microsoft.com/en-us/windows/apps/develop/media-authoring-processing/screen-capture)、[SystemRelativeTime](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.direct3d11captureframe.systemrelativetime)、[MinUpdateInterval](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession.minupdateinterval)。

早期可审查的纯元数据快照见 [Windows GPU 验证结果](benchmarks/windows-gpu.json)，原始运行日志仍在忽略的 verification 目录；未保存任何捕获图像。

本轮扩展基准记录了源端 Present 调用及 DXGI 实际呈现计数，并可在测试进程中用 FOLDVIA_WGC_SOURCE_SYNC_INTERVAL=0/1 比较两种源呈现方式。曾出现约 35 fps 的失败，增加诊断后两种方式均复测约 60 fps；失败日志保留为 video-platform-hardware.log、wgc-live-diagnostic.log 和 wgc-live-unique-pictures.log，不能把该变化全归因为捕获代码修复或宣称所有源的帧率都已稳定。生产代码不读取此测试变量。DXGI 的 Present 调用数与真正显示次数可能不同，依据[帧统计文档](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ns-dxgi-dxgi_frame_statistics)。原有 120 帧不少于 50 fps 的门槛保持不变。
