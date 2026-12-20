# rust-pptx

**单个 7.56 MiB 纯 Rust 排版、审稿与导出引擎：一核四出（原生可编辑 `.pptx` / `.svg` / `.png` / 可 Ctrl+F 检索 `.pdf`），专为 AI Agent 与确定性出版打造。**

[English](README.md) | [简体中文](README.zh-CN.md)

[![npm](https://img.shields.io/npm/v/rust-pptx.svg)](https://www.npmjs.com/package/rust-pptx)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](#1-安装或一键运行)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbid-brightgreen.svg)](Cargo.toml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![MCP Ready](https://img.shields.io/badge/MCP-内置%2010%20个工具-6366f1.svg)](#mcp-服务接入claude-desktop--cursor)

---

<p align="center">
  <img src="docs/assets/hero-gallery.png" alt="rust-pptx 编译生成的 5 张出版与设计工作室级标杆作品" width="100%"/>
</p>

> **无需 Figma，无需 Headless Chrome，无需 LibreOffice，无需 Python。**
> 上面全部 5 张作品——领衔的*经济学人* 暖米白白皮书跨页（`101 ms`）与瑞士包豪斯 A4 美术馆海报（`141 ms`），以及 *Nature* 论文多栏组图、*Linear* 暗黑工程基准卡、CAD 工程红线产品蓝图——均由单个 **7.56 MiB** 二进制从 JSON IR 在 **101–212 ms** 内直接编译为**原生可编辑 PPTX + SVG + 2× PNG + 可检索 PDF**。

---

## 为什么做这个项目

让大模型用 `python-pptx` 写 PPT 或盲写原始 SVG 时，几乎必然撞上三堵墙：

1. **文字动不动溢出、互相重叠**：LLM 不测真实中英文字体宽窄就盲猜坐标；PowerPoint 默认比例行距（`spcPct`）在 Windows / macOS / WPS / LibreOffice 间还会严重漂移。
2. **箭头穿框、标签压线**：裸写 SVG 没有布局求解器，也没有几何连线与防遮挡检测。
3. **工具链臃肿沉重**：装 LibreOffice 渲染预览动辄 1.5 GB、每次冷启动数秒；接 Figma Desktop MCP 又必须挂着桌面客户端与登录授权。

`rust-pptx` 用 **「一核四出 + `--critique` / `--auto-patch` 自审自愈闭环」** 彻底替代整条链路：

<p align="center">
  <img src="docs/assets/critique-before-after.png" alt="--critique 与 --auto-patch 在 19.2ms 内将 7 个排版错误自动修复为 0" width="100%"/>
</p>

上面是真实运行截图：`rust-pptx` 自动检出 **7 个错误**（`TEXT_OVERFLOW`、`ELEMENT_OVERLAP`、`ARROW_CROSSING`、`LABEL_OVERLAP` ×2、`CLIPPED_SLIDE`、`VIEWBOX_CROP`），经 `--auto-patch` 3 轮确定性求解，**19.2 ms** 内全部修复为 **0 错误 / 0 警告**——连线自动绕过障碍节点、中英混排自动缩放贴合边框、画布 `viewBox` 自动扩展消除裁切。

---

## 核心方案对比

| 能力维度 | `rust-pptx` | `python-pptx` + LibreOffice | Figma Desktop MCP | LLM 盲写原始 SVG |
|---|---|---|---|---|
| **运行体积** | **7.56 MiB 单二进制** | ~1.5 GB（Python + LO + 字体栈） | 桌面重型客户端 + 授权 | 无引擎 |
| **四格式全量导出耗时** | **101–212 ms**（SVG + 2× PNG + PDF + PPTX） | 3–12 秒（冷启动 LO） | 秒级 + 网络往返 | 无法自检 |
| **防重叠与自动自愈** | **`--critique`（9 类审计码）+ `--auto-patch`** | 无 | 人工调整 | 无 |
| **中英混排精确排版** | `cosmic-text` 显式挂载字体 + 缺字报告 | 强依赖系统字体，易漂移 | 仅限本地桌面字体 | 字符宽度全靠猜 |
| **可编辑 PPTX + 出版 PDF** | 原生 OOXML + Type0/CID 字体子集嵌入 PDF | 仅 PPTX（LO 转 PDF 易跑版） | 仅导出 | 仅 SVG |
| **AI Agent 接入** | **内置 10 个 stdio MCP 工具** + JSON Schema | 需自写胶水代码 | 绑定桌面端 | 仅靠 Prompt |

---

## 快速上手

### 1. 安装或一键运行

直接通过 **npm / `npx`** 运行（按平台 `optionalDependencies` 分发预编译二进制，零 `postinstall` 脚本、带 Sigstore 溯源认证）：

```bash
# 无需安装，直接运行
npx -y rust-pptx --help

# 或全局安装
npm install -g rust-pptx
```

也可以直接从 [GitHub Releases](../../releases) 下载四平台独立单二进制，或使用 Rust 1.89+ 本地编译：

```bash
cargo build --release --bin rust-pptx
```

### 2. 一条命令生成科研 / 设计矢量图（四出 + 严格审稿）

为保证容器与 CI 下的跨机复现，`rust-pptx` 默认不隐式扫描系统字体；可通过 `--font-dir` 显式挂载字体文件/目录，或在桌面端传 `--system-fonts`：

```bash
rust-pptx figure examples/fig_paper_ieee.json \
  --system-fonts \
  --auto-patch --strict --fail-on-critique \
  --svg out/fig1.svg \
  --png out/fig1.png --png-scale 2.0 \
  --pdf out/fig1.pdf \
  --pptx out/fig1.pptx \
  --critique out/fig1.critique.json
```

加上 `--svg-text-to-path` 可通过 `ttf-parser` 将全部文字转为纯矢量轮廓（零字体依赖 SVG）。

### 3. 生成、审稿并自愈 PPTX 演示文稿

```bash
rust-pptx build examples/sample_deck.json \
  --system-fonts \
  --auto-patch --emit-patched out/patched.json \
  --critique out/report.json --debug-overlay \
  --png-dir out/previews --quantize-png \
  --thumbnail out/grid.png \
  --pptx out/deck.pptx --validate-pptx
```

### 4. 对现有 `.pptx` 做诊断、原地修复与增量编辑

```bash
# 原地修复既有 PPTX 的文字重叠、溢出、出界与 spcPct 行距膨胀
rust-pptx fix broken.pptx -o fixed.pptx --system-fonts

# 跨 XML 拆分 run 批量替换 {{变量}}，并自动修复替换后产生的新溢出
rust-pptx replace template.pptx --replacements vars.json -o filled.pptx --auto-fix --system-fonts

# 重排 / 复制页面（安全克隆图表、嵌入 xlsx、备注、SmartArt 与批注）
rust-pptx rearrange deck.pptx --slides 0,2,2,1 -o reordered.pptx

# 清理孤立媒体与冗余部件 + OPC/OOXML 结构校验
rust-pptx clean deck.pptx -o slim.pptx
rust-pptx validate slim.pptx --critique --strict --system-fonts
```

---

## MCP 服务接入（Claude Desktop / Cursor）

内置零依赖 stdio JSON-RPC 2.0 MCP Server，直接暴露 **10 个结构化工具**（`get_schemas`、`build_figure`、`critique_figure`、`build_deck`、`critique_deck`、`fix_pptx`、`render_pptx`、`inspect_pptx`、`replace_pptx`、`validate_pptx`）：

```json
{
  "mcpServers": {
    "rust-pptx": {
      "command": "npx",
      "args": ["-y", "rust-pptx", "mcp", "--root", "./workspace", "--system-fonts"]
    }
  }
}
```

*（如已将独立 Rust 二进制加入 `PATH`，可直接写 `"command": "rust-pptx"` 并去掉 `"-y", "rust-pptx"`。）*

- `--root <dir>` 将所有请求路径与资源引用严格限制在沙箱目录内，防止目录穿越与超大载荷攻击。
- 可通过 `rust-pptx schema --out-dir schemas` 导出 Draft 2020-12 JSON Schema 供 Agent 约束输出；配套 Skill 定义见 [skills/rust-pptx/SKILL.md](skills/rust-pptx/SKILL.md)。

---

## 5 张标杆作品一览（全部 `--strict` 0 错误 / 0 警告 / 0 缺字）

| # | 流派与题材 | 2× 高清预览 | IR 源码 | 四格式总耗时 |
|---|---|---|---|---|
| 01 | 经济学人 / FT 暖米白白皮书跨页（预测区间带 + 自动避让阈值线） | [fig_whitepaper.png](docs/assets/fig_whitepaper.png) | [fig_whitepaper.json](examples/fig_whitepaper.json) | 101.0 ms |
| 02 | 瑞士国际主义 / 包豪斯 A4 美术馆海报（斜线影线 + 54pt 紧排 + 华文中宋） | [fig_poster.png](docs/assets/fig_poster.png) | [fig_poster.json](examples/fig_poster.json) | 140.9 ms |
| 03 | Nature / NeurIPS 论文多栏组图（MoE + `±1σ` 置信带 + 误差棒） | [fig_paper_ieee.png](docs/assets/fig_paper_ieee.png) | [fig_paper_ieee.json](examples/fig_paper_ieee.json) | 211.7 ms |
| 04 | Linear / Stripe 暗黑工程基准卡（径向聚光 + 点阵 + 三线表） | [fig_comparison_card.png](docs/assets/fig_comparison_card.png) | [fig_comparison_card.json](examples/fig_comparison_card.json) | 189.2 ms |
| 05 | CAD 工程红线产品规格蓝图（十字图纸 + 真高斯阴影 + 锚点引线） | [fig_ui_wireframe.png](docs/assets/fig_ui_wireframe.png) | [fig_ui_wireframe.json](examples/fig_ui_wireframe.json) | 188.3 ms |

---

## 工程质量与实测指标

- **内存安全与零 Panic 纪律**：全仓 `#![forbid(unsafe_code)]`，`src/*.rs` 内 `.unwrap()` / `.expect()` / `unsafe` 均为 **0 处**。
- **测试与源码覆盖率**：35/35 测试全通过；LLVM 覆盖率 **93.05% 行 / 90.57% 区域**（20 个可执行 `src/*.rs` 单文件行覆盖率均 **≥ 85.99%**）。
- **安全与 Fuzz 压测**：内置 ZIP 炸弹、XXE/DTD、XML 深度、超链接协议白名单与路径穿越防护；16 线程 10,000 轮并发 Fuzz 压测（`2,718 exec/s`）**0 崩溃**。
- **多端查看器实战加固**：修复 PowerPoint `notesMaster` 共享主题 `0x80070570` 报错、精确 `<a:spcPts>` 防行距膨胀、WPS 表格边距覆盖兼容；全部 5 张标杆 `.pptx` 通过 PowerPoint 16.0 COM 打开零修复提示，全部 `.pdf` 通过中英文 Ctrl+F 文本检索验证。

---

## 诚实的边界说明

- **预览定位**：PNG / SVG / PDF 渲染面向出版级配图与快速版面验收，不复刻 PPT 切换动画、音视频播放、3D 斜面或复杂艺术字。
- **字体**：Linux 无头容器需通过 `--font-dir` 挂载英文字体与中文字体（如 Noto Sans/Serif）；导出的 `.pptx` 遵循 PowerPoint 常规不内嵌字体文件，而 `.pdf` 会自动子集化嵌入已用 TrueType/OpenType 字体。

---

## 开源协议

采用 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 双许可协议，可任选其一使用。
