# PicView

Windows 轻量图片 / PDF 查看器。Rust + Win32 GDI 全自绘，单进程、无运行时依赖、启动即开。

当前版本 **v0.3.5**

## 特性

- **快**：启动 77–169 ms，常驻内存约 20 MB 工作集；对比旧版 Electron 方案（0.6–1.1 s / 9 进程 / ~500 MB）为同一台机器实测
- **图片**：WIC 解码，支持 JPG / PNG / GIF / BMP / TIFF / WebP / ICO 等
- **PDF**：运行时加载 `pdfium.dll`，无需编译期链接
- **PSD**：内嵌解析器，直接读合成图（8 位 RGB / 灰度 / CMYK，raw 与 RLE 压缩）；缩略图优先取文件内嵌 JPEG，大文件也秒出
- **像素级准确**：小图按 100% 原尺寸显示，不插值放大，不出噪点；大图按窗口等比缩放（HALFTONE）
- **胶片条**：同目录缩略图预览，后台分批生成，不阻塞界面
- **明暗主题**：跟随系统 / 手动切换，标题栏同步沉浸式深色
- **无闪烁**：全窗双缓冲，一次 `BitBlt` 上屏
- **操作**：滚轮缩放、拖拽平移、旋转、上一张/下一张、空格翻页
- **打印**：`Ctrl+P` 调系统打印对话框，按纸张比例居中排版
- **剪贴板**：`Ctrl+C` 复制当前图
- **文件关联**：一键把常见图片/PDF 格式关联到本体

## 编译

```bash
# 需要 Rust 1.75+，Windows 目标
cargo build --release
```

MSVC 与 `x86_64-pc-windows-gnu` 工具链均可。产物为 `target/release/PicView.exe`。

依赖仅 `windows` crate 0.58，无第三方 GUI 框架。

## 运行

把 `pdfium.dll` 放在可执行文件同目录：

```
PicView.exe
pdfium.dll      # 仅 PDF 需要；缺省时图片功能不受影响
```

双击 exe 或把图片/PDF 拖到窗口上即可打开。命令行 `PicView.exe <文件路径>` 直接打开指定文件。

### pdfium.dll

本仓库 `vendor/bin/pdfium.dll` 即运行所需文件（8.1 MB，来自 [bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries)）。

## 使用

| 操作 | 快捷键 |
|---|---|
| 上一张 / 下一张 | `←` `→` / `PageUp` `PageDown` |
| 缩放 | 滚轮 / `+` `-` |
| 实际大小（100%） | 双击画面 / `Ctrl+0` |
| 旋转 | `R` |
| 复制图片 | `Ctrl+C` |
| 打印 | `Ctrl+P` |
| 打开文件 | `Ctrl+O` |
| 切换主题 | 顶栏右侧日/月按钮 |
| 右键 | 打印、复制、旋转、设为壁纸、在资源管理器中显示 |

## 目录结构

```
src/main.rs     窗口、绘制、菜单、胶片条、打印、剪贴板、关联（全部逻辑）
src/pdf.rs      pdfium 动态加载与页面渲染
vendor/bin/     pdfium.dll
assets/         应用图标
```

## 已知限制

- 仅 Windows（依赖 Win32 GDI / WIC / DWM）
- PSD 只显示合并后的合成图，不能浏览图层、不能保存图层编辑；不支持 PSB 大文档与 16 位深度
- 不支持 RAW、HEIC
- 动图只显示首帧
- 超大图（>100 MP）解码会有明显等待

## 许可

私有项目，未授权分发。
