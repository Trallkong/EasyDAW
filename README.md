# easy_daw

一个用 [GPUI](https://gpui.rs) 写的最小 DAW 原型：4 条音轨、钢琴卷帘（音符摆放）、4 小节循环播放，以及 **VST3 乐器插件** 支持。

![layout](https://img.shields.io/badge/UI-GPUI%200.2-4F8DF7) ![audio](https://img.shields.io/badge/audio-cpal-45C486) ![vst3](https://img.shields.io/badge/plugin-VST3%20%28x64%29-FF9A4D)

![easy_daw 主界面](docs/screenshot.png)

## 功能

- **GPUI 原生界面**：深色 DAW 布局，顶栏走带、左侧音轨、中央钢琴卷帘、右侧乐器/参数面板。
- **钢琴卷帘**
  - 左键空白处添加音符（1/16 吸附）
  - 拖动音符改变音高和位置
  - 拖动音符右边缘调整长度
  - 右键删除音符
  - 空白、音符移动、长度调整和播放头拖动使用不同的鼠标光标
  - 选中音符白色描边
  - 八度切换（`OCT −` / `OCT +`）
- **走带**
  - Play / Stop（空格键也能切换）
  - 拖动黄色播放头定位；停止时定位后，下次播放从该位置开始
  - BPM ±2（40–240），或连续点击 **TAP** 敲击测速（取最近 4 个间隔，停顿超过 2 秒重新计数）
  - 4 小节（16 拍）循环，播放头实时跟着走
- **4 条音轨**，每条音轨可独立静音、独立加载插件。
- **撤销/重做**：`Ctrl+Z` / `Ctrl+Shift+Z`（也支持 `Ctrl+Y`），覆盖音符编辑和 BPM 修改；一次拖动只记为一步。
- **内置合成器**：32 复音、ADSR、立体声展开，开箱即用。
- **VST3 乐器宿主**
  - 每个音轨可加载一个 64 位 VST3 `.vst3` 乐器 bundle
  - 通过 `vst3-host` 读取插件元数据和参数，并在右侧以步进控件调整
  - MIDI 音符以 sample offset 形式发送，同时向插件提供 BPM、拍号和播放位置
  - 插件加载、渲染、参数读写全部在独立音频引擎线程中完成
- **演示工程**：内置 Lead / Bass 两个声部的示例音符，打开即可 Play。

## 运行

需要 Rust stable（本项目在 Rust 1.99 / Windows x64 上开发）和 Windows 桌面环境。

```powershell
cargo run --release
```

也可以把 VST3 插件 bundle 路径作为第一个参数，启动时自动加载到第一条音轨：

```powershell
cargo run --release -- "C:\Program Files\Common Files\VST3\YourInstrument.vst3"
```

> 第一次编译 GPUI 需要几分钟。

默认使用系统首选输出设备。如果音频设备不可用，界面仍可正常编辑，顶部会显示 `audio offline`，底部状态栏给出原因。

> 首次运行如果 Windows 防火墙询问网络访问，可以直接取消：这个最小 DAW 本身不使用网络。

### 快捷键

| 操作 | 快捷键 |
| --- | --- |
| 播放 / 停止 | `Space` |
| 撤销 | `Ctrl+Z` |
| 重做 | `Ctrl+Shift+Z` 或 `Ctrl+Y` |

### 加载 VST3 插件

1. 左侧选一条音轨。
2. 右侧点击 **Load VST3…**，选择 64 位 VST3 乐器 bundle（例如 `C:\Program Files\Common Files\VST3\YourInstrument.vst3`）。
3. 插件加载成功后音轨名称下方会显示插件名，右侧出现参数步进控制。
4. 点 **Use Synth** 可以随时切回内置合成器。

> Windows 上 VST3 通常是以 `.vst3` 结尾的 **文件夹**。文件选择器用于选择文件夹，请选择对应的 `.vst3` bundle；也可将完整路径作为命令行启动参数。

## 代码结构

```
src/
  main.rs    GPUI 视图、钢琴卷帘交互、动态光标、TAP 测速、撤销/重做、VST 文件选择
  engine.rs  音频线程、cpal 输出、音符调度、内置合成器、VST3 宿主
```

### 测试

```powershell
# 格式、静态检查和全部默认测试
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

可选：用真实 VST3 乐器做离线渲染测试（需要给出一个不依赖额外预设或授权、能直接发声的插件）：

```powershell
$env:EASY_DAW_TEST_VST3='C:\Program Files\Common Files\VST3\YourInstrument.vst3'
cargo test vst3_render_produces_audio -- --ignored --nocapture
```

### 设计要点

- 音频线程拥有所有 VST 实例，cpal 回调只从共享队列取样本。
- UI 和音频线程通过 crossbeam channel 通信，播放位置通过原子变量读取。
- 每个音频块的音符 on/off 事件按采样偏移排序后发送，VST 插件通过 `processReplacing` 渲染。
- VST3 插件通过 `vst3-host`（底层为 `vst3` COM 绑定）加载；宿主通过 VST3 `ProcessContext` 提供 tempo、拍号和播放位置。
- 修改音符时会替换该音轨的整个音符序列，并向插件发送 all-notes-off，避免挂音。
- 撤销/重做保存所有音轨音符与 BPM 的快照；一次拖动作为一个事务提交，最多保留 100 步。
- 悬停光标和点击操作共用同一套音符命中判断，确保“调整长度”提示与实际拖动行为一致。

## 已知限制（这是“最小 DAW”，不是完整工作站）

- 只支持 **VST3**；VST2、AU、CLAP 均不支持。
- 只支持 **64 位**插件（宿主是 x64 进程）。
- 没有嵌入原生插件编辑器窗口，参数通过右侧步进控件调节。
- 插件在宿主进程内加载；如果插件崩溃，主程序也会退出。`vst3-host` 的进程隔离模式尚未启用。
- 插件是否发声取决于插件自身。某些随商业 DAW 捆绑、依赖专用宿主扩展/工厂预设/授权的插件可能可以加载并显示参数，但保持静音；请优先使用可独立运行的第三方 VST3 乐器。
- 没有音频轨录音、音频剪辑、MIDI 输入/导出、工程保存、混音台、自动化和插件扫描。
- 撤销/重做只覆盖音符编辑与 BPM；播放头、轨道选择、静音和插件状态不会写入历史。
- 每次修改音符会重发整条音轨的 note list；对小型工程足够，大规模工程需要增量更新。
- 循环固定为 4 小节、4/4 拍。

## 后续可以加什么

- 插件目录扫描 + 最近使用列表
- 拖动参数条 / 插件原生编辑器（HWND 嵌入）
- MIDI 键盘输入与 MIDI 文件导入
- 音轨音量/声像、发送与主总线
- 工程序列化、WAV 导出
- 可拖动的循环区间和缩放

## 说明

本项目已移除停止维护的 `vst`（VST2）依赖，改用基于现代 VST3 绑定的 `vst3-host`。当前只启用其核心宿主能力，未启用 CPAL 后端、进程隔离和插件编辑器嵌入。

## 许可证

本项目采用 [MIT License](LICENSE) 授权，Copyright © 2026 Trallkong。
