# rust-pptx

**单个约 8.6 MiB 纯 Rust 排版、审稿、无损手术刀式编辑与导出引擎：一核四出（原生可编辑 `.pptx` / `.svg` / `.png` / 可 Ctrl+F 检索 `.pdf`），专为 AI Agent 与确定性出版打造。**

[English](README.md) | [简体中文](README.zh-CN.md)

[![npm](https://img.shields.io/npm/v/rust-pptx.svg)](https://www.npmjs.com/package/rust-pptx)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](#1-安装或一键运行)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbid-brightgreen.svg)](Cargo.toml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![MCP Ready](https://img.shields.io/badge/MCP-内置%2013%20个工具-6366f1.svg)](#mcp-服务接入claude-desktop--cursor)
[![rust-pptx MCP server – quality and maintenance score on Glama](https://glama.ai/mcp/servers/feedseawave/rust-pptx/badges/score.svg)](https://glama.ai/mcp/servers/feedseawave/rust-pptx)

---

<p align="center">
  <img src="docs/assets/hero-gallery.png" alt="rust-pptx 编译生成的 5 张出版与设计工作室级标杆作品" width="100%"/>
</p>

> **无需 Figma，无需 Headless Chrome，无需 LibreOffice，无需 Python。**
> 上面全部 5 张作品——领衔的*经济学人* 暖米白白皮书跨页与瑞士包豪斯 A4 美术馆海报，以及 *Nature* 论文多栏组图、*Linear* 暗黑工程基准卡、CAD 工程红线产品蓝图——均已作为**参数化内置模板**直接打包进二进制（`rust-pptx template build`），单个约 **7–9 MiB** 二进制（Windows x64 为 **8.57 MiB**）在 **~100–350 ms** 内直接编译为**原生可编辑 PPTX + SVG + 2× PNG + 可检索 PDF**。

---

## 为什么做这个项目

让大模型用 `python-pptx` 写 PPT、改已有公司 PPT 或盲写原始 SVG 时，几乎必然撞上四堵墙：

1. **文字动不动溢出、互相重叠**：LLM 不测真实中英文字体宽窄就盲猜坐标；PowerPoint 默认比例行距（`spcPct`）在 Windows / macOS / WPS / LibreOffice 间还会严重漂移。
2. **改已有 `.pptx` 极易改炸**：手改 XML 常导致图表缓存与内嵌 `.xlsx` 脱节（双击编辑弹回旧数）、合并单元格 `rowSpan`/`vMerge` 损坏、换图拉伸变形、删动画形状触发 PowerPoint 修复弹窗，或把未改动页面的母版与切换效果全部洗掉。
3. **箭头穿框、标签压线**：裸写 SVG 没有布局求解器，也没有几何连线与防遮挡检测。
4. **工具链臃肿沉重**：装 LibreOffice 渲染预览动辄 1.5 GB、每次冷启动数秒；接 Figma Desktop MCP 又必须挂着桌面客户端与登录授权。

`rust-pptx` 用 **「一核四出 + 事务化无损 PPTX 外科编辑 + `--critique` / `--auto-patch` 自审自愈闭环」** 彻底替代整条链路：

<p align="center">
  <img src="docs/assets/critique-before-after.png" alt="--critique 与 --auto-patch 在 16.8ms 内将 7 个排版错误自动修复为 0" width="100%"/>
</p>

上面是真实运行截图：`rust-pptx` 自动检出 **7 个错误**（`TEXT_OVERFLOW`、`ELEMENT_OVERLAP`、`ARROW_CROSSING`、`LABEL_OVERLAP` ×2、`CLIPPED_SLIDE`、`VIEWBOX_CROP`），经 `--auto-patch` 4 轮确定性求解，**16.8 ms** 内全部修复为 **0 错误 / 0 警告**——连线自动绕过障碍节点、溢出段落自动缩放贴合边框、画布 `viewBox` 自动扩展消除裁切。

---

## 核心方案对比

| 能力维度 | `rust-pptx` | `python-pptx` + LibreOffice | Figma Desktop MCP | LLM 盲写原始 SVG |
|---|---|---|---|---|
| **运行体积** | **~7–9 MiB 单二进制**（Win64 为 8.57 MiB） | ~1.5 GB（Python + LO + 字体栈） | 桌面重型客户端 + 授权 | 无引擎 |
| **四格式全量导出耗时** | **~100–350 ms**（SVG + 2× PNG + PDF + PPTX） | 3–12 秒（冷启动 LO） | 秒级 + 网络往返 | 无法自检 |
| **防重叠与自动自愈** | **`--critique`（9 类审计码）+ `--auto-patch` + 局部作用域自愈** | 无 | 人工调整 | 无 |
| **中英混排精确排版** | `cosmic-text` 显式挂载 + 跨平台字体等价别名 + 缺字报告 | 强依赖系统字体，易漂移 | 仅限本地桌面字体 | 字符宽度全靠猜 |
| **可编辑 PPTX + 手术刀改稿** | 原生 OOXML + **事务化 `rust-pptx edit`**（图表+内嵌 Excel 双同步、合并单元格安全改行、未改页面字节级无损）+ 子集嵌入 PDF | 仅 PPTX（手改 XML 易破坏 Excel/合并格） | 仅导出 | 仅 SVG |
| **AI Agent 接入** | **内置 13 个 stdio MCP 工具** + 5 套参数化模板 + 4 份冻结 `v1.0.0` Schema | 需自写胶水代码 | 绑定桌面端 | 仅靠 Prompt |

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

也可以直接从 [GitHub Releases](../../releases) 下载五平台独立单二进制（Linux x64/arm64、macOS arm64/x64、Windows x64），或使用 Rust 1.89+ 本地编译：

```bash
cargo build --release --bin rust-pptx
```

### 2. 直接套用 5 套内置参数化模板（无需手写长 JSON）

无需从零拼写几百行 Layout IR，只需传几行业务参数即可一键出图（未传字段自动保留精选默认值）：

```bash
# 查看 5 套内置模板（economist_spread / linear_kpi_card / nature_multipanel / bauhaus_poster / cad_redline_spec）及参数定义
rust-pptx template list --json

# 一键编译经济学人白皮书跨页为四格式（可省略 --params 直接渲染默认样例）
rust-pptx template build economist_spread \
  --params my_briefing.json \
  --system-fonts --auto-patch --strict --fail-on-critique \
  --svg out/spread.svg --png out/spread.png --pdf out/spread.pdf --pptx out/spread.pptx
```

### 3. 一条命令生成自定义科研 / 设计矢量图（四出 + 严格审稿）

为保证容器与 CI 下的跨机复现，`rust-pptx` 默认不隐式扫描系统字体；可通过 `--font-dir` 显式挂载字体文件/目录，或在桌面端传 `--system-fonts`（内置 Windows / macOS / Linux 跨平台等价字体回退别名，防止在 Linux/macOS 上找不到 `Segoe UI`/`Georgia` 导致排版失效）：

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

### 4. 生成、审稿并自愈 PPTX 演示文稿

```bash
rust-pptx build examples/sample_deck.json \
  --system-fonts \
  --density-preset presentation \
  --max-image-dpi 220 \
  --auto-patch --emit-patched out/patched.json \
  --critique out/report.json --debug-overlay \
  --png-dir out/previews --quantize-png \
  --thumbnail out/grid.png \
  --pptx out/deck.pptx --validate-pptx
```

- **高密度一页纸 / 看板预设**：传 `--density-preset executive-dense`（或在 JSON 中写 `"constraints": { "preset": "executive_dense" }`，允许 8.5pt 正文、7.5pt 注释、16pt 标题与 25–90% 密度，同时仍严控零重叠与零溢出）或 `academic-figure`，支持单字段覆写。
- **多格式图片与按需降采样**：原生支持 PNG、JPEG、SVG、纯 Rust **WebP**（有损/无损/透明通道）与 **GIF**，自动转码为 PowerPoint/PDF/SVG 通用资产；默认保留原始无损字节，传 `--max-image-dpi 220`（配可选 `--image-quality`）按显示框抗锯齿面积平均降采样，超大 4K 配图体积可缩减 >95%。

### 5. 对现有 `.pptx` 做无损手术刀式编辑、诊断与原地修复（`v1.0.0`）

`rust-pptx edit` 基于声明式、事务化的 **`PptxEditPlan`**（[pptx-edit-plan.schema.json](schemas/pptx-edit-plan.schema.json)），对任意既有企业模板或 PowerPoint 原生 `.pptx` 执行**局部 XML 手术**——未触及的页面、母版、`<p:timing>` 动画、`<p:transition>` 切换、批注与 `<p:extLst>` 厂商扩展**字节级无损保留**，任一步失败即整体回滚：

```bash
# 一条命令完成事务化手术编辑：图表+内嵌 Excel 双同步、合并单元格表格增删改行、
# WebP/GIF 无变形换图、继承母版主题插入新卡片/页面、安全删节点清理悬空动画、
# 仅对改动区域执行局部自愈，并输出改动页前后对比 PNG
rust-pptx edit corp_deck.pptx \
  --ops edit_plan.json \
  -o corp_deck.updated.pptx \
  --auto-fix-scope modified \
  --diff-dir out/diffs \
  --report out/edit_report.json \
  --system-fonts

# 一键无变形换图（自动按 cover/contain 重算 <a:srcRect>，不破坏其它页共享媒体）
rust-pptx replace-image deck.pptx --slide 0 --shape-name "HeroImage" --image hero.webp --fit cover --max-image-dpi 220 -o out.pptx

# 原地修复既有 PPTX 的文字重叠、溢出、出界与 spcPct 行距膨胀
rust-pptx fix broken.pptx -o fixed.pptx --system-fonts

# 跨 XML 拆分 run 批量替换 {{变量}}，并自动修复替换后产生的新溢出
rust-pptx replace template.pptx --replacements vars.json -o filled.pptx --auto-fix --system-fonts

# 重排 / 复制页面（安全克隆图表、嵌入 xlsx、备注、SmartArt 与批注）
rust-pptx rearrange deck.pptx --slides 0,2,2,1 -o reordered.pptx

# 清理孤立媒体/冗余部件 + 按显示尺寸降采样超大嵌入图片 + OPC/OOXML 结构校验
rust-pptx clean deck.pptx -o slim.pptx --max-image-dpi 220
rust-pptx validate slim.pptx --critique --strict --system-fonts
```

支持全部 11 类原子操作：`update_text`、`set_bounds`（含旋转与 `z_order` 层级）、`set_style`、`update_table`（单元格改写、克隆样式增行、自动修复 `rowSpan`/`vMerge` 的删行与列宽调整）、`update_chart`（Chart XML + 内嵌 `.xlsx` 双同步）、`replace_image`、`insert_node`（自动继承母版配色字体 + 最大空闲区自动落位）、`insert_slide_from_ir`、`delete_shape`（自动清理 `<p:timing>` 动画悬空引用）、`delete_slide`、`update_notes`（缺备注母版时自动创建并隔离 `theme2.xml`）；选择器支持 `shape_id` / `shape_name` / `placeholder_type` / `text_contains` / `kind` / 嵌套 `group_path`（`<p:grpSp>`）精确命中。

---

## MCP 服务接入（Claude Desktop / Cursor）

内置零依赖 stdio JSON-RPC 2.0 MCP Server，直接暴露 **13 个结构化工具**（`get_schemas`、`list_templates`、`build_from_template`、`build_figure`、`critique_figure`、`build_deck`、`critique_deck`、`edit_pptx`、`fix_pptx`、`render_pptx`、`inspect_pptx`、`replace_pptx`、`validate_pptx`）：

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
- 可通过 `rust-pptx schema --out-dir schemas` 导出全部 **4 份冻结 `v1.0.0` Draft 2020-12 JSON Schema**（`layout-ir` / `figure` / `critique-report` / `pptx-edit-plan`）供 Agent 约束输出；配套 Skill 定义见 [skills/rust-pptx/SKILL.md](skills/rust-pptx/SKILL.md)。

---

## 5 张标杆作品一览（全部 `--strict` 0 错误 / 0 警告 / 0 缺字）

| # | 流派与题材 | 2× 高清预览 | IR 源码 | 四格式总耗时 |
|---|---|---|---|---|
| 01 | 经济学人 / FT 暖米白白皮书跨页（预测区间带 + 自动避让阈值线） | [fig_whitepaper.png](docs/assets/fig_whitepaper.png) | [fig_whitepaper.json](examples/fig_whitepaper.json) | 101.0 ms |
| 02 | 瑞士国际主义 / 包豪斯 A4 美术馆海报（斜线影线 + 54pt 紧排 + 网格底纹） | [fig_poster.png](docs/assets/fig_poster.png) | [fig_poster.json](examples/fig_poster.json) | 140.9 ms |
| 03 | Nature / NeurIPS 论文多栏组图（MoE + `±1σ` 置信带 + 误差棒） | [fig_paper_ieee.png](docs/assets/fig_paper_ieee.png) | [fig_paper_ieee.json](examples/fig_paper_ieee.json) | 211.7 ms |
| 04 | Linear / Stripe 暗黑工程基准卡（径向聚光 + 点阵 + 三线表） | [fig_comparison_card.png](docs/assets/fig_comparison_card.png) | [fig_comparison_card.json](examples/fig_comparison_card.json) | 189.2 ms |
| 05 | CAD 工程红线产品规格蓝图（十字图纸 + 真高斯阴影 + 锚点引线） | [fig_ui_wireframe.png](docs/assets/fig_ui_wireframe.png) | [fig_ui_wireframe.json](examples/fig_ui_wireframe.json) | 188.3 ms |

---

## 工程质量与实测指标

- **内存安全与零 Panic 纪律**：全仓 `#![forbid(unsafe_code)]`，`src/**/*.rs` 内 `.unwrap()` / `.expect()` / `unsafe` 均为 **0 处**。
- **高覆盖率与三平台真字体发布硬门禁**：**58/58** 测试全通过，全仓 LLVM 源码覆盖率达 **94.47% 行覆盖 / 91.48% 区域覆盖 / 91.48% 函数覆盖**（26/26 个源码模块全部 >= `91.2%`）；Ubuntu CI 安装 Liberation/DejaVu/Noto/Noto-CJK 并强制 `RUST_PPTX_REQUIRE_FONTS=1`（绝不静默跳过字体测试），内置全部 4 份冻结 `v1.0.0` Schema（`schemas/*.json`）逐字节防漂移单测；`.github/workflows/release.yml` 强制三平台 `verify` 门禁全绿后才允许编译发布 GitHub Release 与 npm。
- **安全与 Fuzz 压测**：内置 ZIP 炸弹、XXE/DTD、XML 深度、超链接协议白名单与路径穿越防护；16 线程 10,000 轮并发 Fuzz 压测（`2,718 exec/s`）**0 崩溃**。
- **多端查看器实战与 PowerPoint 16.0 COM 往返验证**：修复 PowerPoint `notesMaster` 共享主题 `0x80070570` 报错、精确 `<a:spcPts>` 防行距膨胀、WPS 表格边距兼容；全部 5 套内置模板、WebP/GIF/`--max-image-dpi 220` 样例，以及 **5 页 / 150→155 形状 / 12 图表+内嵌 Excel / 覆盖全部 11 类 `EditOp` 的 35-op 极限压测**（对照页 SHA-256 逐字节一致、12 份内嵌 `.xlsx` 双同步、合并单元格锚点删除与行插入、4K→220 DPI 图片体积压缩 98.6%、透明 WebP/GIF 换图、`<p:timing>` 动画安全删形、继承母版插入新卡与新页、新增备注及 `modified` 作用域局部回流）均通过 PowerPoint 16.0 COM 打开并出图核验**零修复提示**，全部 `.pdf` 通过中英文 Ctrl+F 检索验证。

---

## 诚实的边界说明

- **预览定位**：PNG / SVG / PDF 渲染面向出版级配图与快速版面验收，不复刻 PPT 切换动画、音视频播放、3D 斜面或复杂艺术字。
- **字体**：Linux 无头容器需通过 `--font-dir` 挂载英文字体与中文字体（如 Noto Sans/Serif）；导出的 `.pptx` 遵循 PowerPoint 常规不内嵌字体文件，而 `.pdf` 会自动子集化嵌入已用 TrueType/OpenType 字体。

---

## 开源协议

采用 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 双许可协议，可任选其一使用。
