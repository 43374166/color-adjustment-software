# 磨皮（Skin Smoothing）v1.7.0

日期：2026-11-30
范围：Rust 核心 `fdxmp-core::retouch::smooth` + FFI + iOS 修图工作台。
参考对象：Portraiture 5（Imagenomic）的「保纹理磨皮」观感——皮肤平滑、睫毛 / 唇线 /
发丝 / 眼镜框等强边缘保持锐利、肤色不偏。

---

## 1. 交互

修图 Tab → 底部工具条「磨皮」：

| 控件 | 行为 |
| --- | --- |
| **自动磨皮** | `识别（人脸 / 皮肤蒙版）→ 核心按皮肤占比 / 毛孔纹理 / 人脸大小算一组参数 → 直接应用`；面板顶部显示建议值，并给一句说明（「毛孔 / 噪点明显：自动强度已调高」等） |
| 强度 0..100 | 磨皮总体混合比例（0 = 原样） |
| 细节 0..100 | 高频保留量：0 = 全平（塑料），50 = 默认，100 = 全留（几乎不磨） |
| 半径 0..100 | 基础层窗口：越大越像「大块光影平滑」，越小越贴毛孔 |
| 重置 | 只清磨皮三个参数，其它修图（去瑕疵 / 肤色 / 塑形 / 预设）保留 |

磨皮与其它环节**叠加生效**：`去瑕疵 → 频率分离（预设）→ 磨皮（本模块）→ 统一肤色 →
塑形`，只改像素、不动调色参数；滑杆拖动 0.35s 防抖重算，松手立即重算。

参数落在 `RetouchParams`（JSON 与两端字段一一对应）：

```json
{ "smooth": 52, "smooth_detail": 45, "smooth_radius": 48 }
```

`0` 视为「未设置」：`smooth_detail` / `smooth_radius` 按 50 兜底，老编辑记录 / 旧预设不受影响。

---

## 2. 算法（为什么快 + 为什么不糊）

```
亮图 Y ──► 缩略图（长边 ≤1024）──► 引导滤波 guided(Y, Y, r, eps) ──► 基础层 q
                                                                    │
全分辨率 Y ───────────────────────────────────────────────► 上采样 q'
                                                                    │
       detail = Y − q'   ──►   细节保留（detail 滑杆） + 梯度闸门（强边缘 94% 全留）
                                                                    │
       outY = Y + (q' − Y) × (1 − gain) × 强度 × 皮肤权重
                                                                    │
       R/G/B 三通道同时平移 (outY − Y)  ← 只动亮度，色度不变（不偏色）
```

要点：

- **基础层在缩略图上算**：引导滤波 O(N)、盒均值用滑动窗口；大半径磨皮（半径 100 ≈ 32px）
  也不用全分辨率大核，速度快且观感稳定（大图小图一致）。
- **全分辨率只做一次混合**（rayon 按行并行）：1161×1600（1.86MP）实测 ≈ 68ms，
  2048 长边 ≈ 100–110ms（桌面 CPU），iPhone 同量级；滑杆可交互预览。
- **边缘保护双保险**：引导滤波本身保边 + 局部梯度闸门（`smoothstep(0.14, 0.42, |∇Y|)`）。
  皮肤纹理（毛孔 / 细纹，梯度小）照磨，睫毛 / 唇线 / 发丝 / 眼镜框（梯度大）几乎不动。
- **色度不动**：只改 Y，再把同一个亮度差平移到 R/G/B——避免旧频率分离「逐通道平滑」带来的偏色。
- **皮肤作用域**：皮肤蒙版 → 人脸 → 人像 → 全图兜底；蒙版先羽化（长边 2%，上限 24px），
  避免边界出现硬边。iOS 缺人脸解析模型时自动落到人脸 / 人像，不再整张图一起磨。

回归测试（`cargo test -p fdxmp-core --lib retouch::smooth`）：

| 测试 | 锁定行为 |
| --- | --- |
| `smooth_reduces_texture_inside_mask_only` | 蒙版内高频方差下降 ≥20%；蒙版外**一个字节都不许变** |
| `smooth_preserves_chroma` | 三通道同步平移，通道差（色度）误差 < 1/255 |
| `suggestion_is_in_range_and_prefers_more_strength_on_texture` | 自动建议落在 0..100；纹理越强建议强度越高 |
| `suggestion_without_masks_still_works` | 没有蒙版 / 没有模型也能给保守建议 + 说明文案 |

性能回归（顺带把 `box_blur` 从「逐像素 Option 闭包」改成滑动窗口）：

| 场景（1161×1600，1.86MP） | 改前 | 改后 |
| --- | --- | --- |
| 磨皮强度 80 / 细节 40 / 半径 55 | ≈ 148ms | ≈ 68ms |
| 修图链固定开销（含蒙版羽化） | ≈ 105ms | ≈ 50ms（无蒙版时跳过羽化） |

---

## 3. 模型链路

### 3.1 现在随 iOS 包的模型

`packaging/ios` CI 把模型放进 `dist/ios/models`（XcodeGen 以 folder resource 复制进
`Fdxmp.app/models/`，核心默认从可执行文件同级的 `models/` 取）：

| 任务 | 模型 | 大小 | 许可 | 用途 |
| --- | --- | --- | --- | --- |
| 人脸检测 | SCRFD-2.5G（bnkps） | 4.6 MB | MIT | 人脸框 + 5 点对齐 |
| 人脸解析 19 类 | **BiSeNet-19（自转，512²）** | 53.2 MB | MIT | **皮肤 / 五官 / 头发蒙版 → 磨皮作用域** |
| 五官关键点 | MediaPipe FaceMesh v2 | 4.9 MB | Apache-2.0 | 478 点（脸部塑形） |
| 主体抠图 | U²-Netp | 4.4 MB | Apache-2.0 | 主体蒙版 |
| 导出超分 | Real-ESRGAN 紧凑版 | 4.9 MB | BSD-3 | 导出增强 |

> **v1.7.0 修复的重要缺口**：`OnnxStages::load` 里 BiSeNet-19 是**必需阶段**
> （`let parser = BiseNetParser::load(registry)?`），而 iOS 打包清单之前漏了它 →
> 手机端整条 AI 修图运行时加载失败，磨皮只能按全图做、`retouch_analyze` 直接报错。
> 本次把 `models/face_parsing_bisenet19_fp32.onnx` 加进 iOS 打包（SHA-256
> `2453dcc1592590d1f9f7b064b3031c20f35bca74375445d23ab7f5ad3c38ea2f`，CI 里 `shasum -c` 校验），
> 皮肤蒙版才真正由模型给出。IPA 体积 79MB → 约 132MB（未签名，Sideloadly 侧载）。

### 3.2 `onnxs/` 里这三个模型——逐个体检结果

用新工具 `python tools/onnx_check.py onnxs/*.onnx` 审计（原始导出见
`reports/onnx_model_audit.md`），**三个都不能用**：

| 文件 | 大小 | 体检结果 | 失败点 |
| --- | --- | --- | --- |
| `MODEL__301__1033.onnx` | 11.5 MB | ✘ 不是合法 ONNX | 前 **8192 字节**被高熵数据替换（`55a0fdc1…`），protobuf 从第 8190 字节「半个节点」处才续上 → 解析失败 |
| `MODEL__601__1033.onnx` | 19.9 MB | ✘ 不是合法 ONNX | 同上（前 8192 字节被换，`9d209636…`） |
| `MODEL__701__1033.onnx` | 7.9 MB | ✘ 权重损坏 | 能解析（opset 11，`1×3×512×512 → 1×4×512×512`），但 4 个权重张量含 NaN / ±3.4e38：`encoder.layers.11.conv3x1_2.weight`(35 个)、`encoder.layers.14.conv3x1_1.weight`(56)、`decoder.layers.0.conv.weight`(8)、`onnx::Conv_587`(9) → 实测输出**全 NaN** |

来源与用途（`D:\P5` 逆向工程记录 + 资源哈希核对）：

- 三个文件与 `Portraiture5.8bf` 的 `MODEL/301、601、701` 资源**逐字节一致**，
  损坏在源文件里，不是导出脚本写坏的；
- 插件代码里：`301 → im::cvmodel::face_detector`、`601 → im::cvmodel::face_features`、
  `701 → im::cvmodel::human_detector`——**是检测 / 分割网络，不是磨皮网络**；
- `MODEL__701__1033.onnx` 元数据写着 `copyright 2024 Imagenomic LLC. All rights reserved`
  （Portraiture 5 的商业模型）；`301/601` 是 YOLOv8 系（Ultralytics **AGPL-3.0**）导出的检测头。

结论：**不随包、不入库**（`onnxs/` 保持未跟踪）。原因有三——文件已损坏、不是磨皮算法、
许可证不允许随 App 分发（AGPL 会传染整个 App）。这也是本次用「自研算法 + MIT 的
BiSeNet-19 皮肤蒙版」实现磨皮的原因。

### 3.3 想换成自己的磨皮网络时怎么接

模型是配置驱动的（`crates/core/src/smartmask/spec.rs` 的 `ModelSpec`），换模型只改配置：

1. 把 ONNX 放进模型目录（手机端 = `dist/ios/models/`，桌面 = exe 同级 `models/`）；
2. `python tools/onnx_check.py 你的模型.onnx` —— 必须「通过」，且输入固定 `1×3×H×W`；
3. 在注册表加一条 `ModelSpec`：`task` / `path` / `sha256` / 输入尺寸 / 归一化
   （mean·std·scale）/ 输出名 / 后处理（softmax、阈值）/ `license`；
4. `cargo test -p fdxmp-core --lib smartmask::spec` 校验配置；随包时把 SHA 写进
   `.github/workflows/ios-ipa.yml` 的 `shasum -c` 清单。

磨皮本身吃的是**皮肤蒙版**（0..1 权重平面）：如果你的模型输出皮肤 / 人脸分割，
按第 3 步接进 `ModelTask::FaceParse` 即可；如果输出的是「磨好的图」，
在 `retouch::smooth::apply` 里按强度与 `q'` 线性混合（保留现有边缘保护与色度不变）。

---

## 4. 文件

| 层 | 文件 | 改动 |
| --- | --- | --- |
| 核心算法 | `crates/core/src/retouch/smooth.rs`（新增 691 行） | 引导滤波磨皮 + 自动建议 + 4 个回归测试 |
| 修图管线 | `crates/core/src/retouch/mod.rs` | 新参数 `smooth / smooth_detail / smooth_radius`；皮肤兜底；`box_blur` 提速 |
| 识别会话 | `crates/core/src/smartmask/runtime.rs` | `retouch_smooth_suggestion`（优先复用识别会话的蒙版） |
| FFI | `crates/ffi/src/lib.rs`、`crates/ffi/include/fdxmp.h` | `fdxmp_retouch_suggest_smooth` |
| iOS 桥 | `platforms/ios/Fdxmp/NativeCore.swift` | `retouchSuggestSmooth` |
| iOS 模型 | `platforms/ios/Fdxmp/EditState.swift` | `RetouchUi` 三个字段 + `SmoothSuggestionUi` |
| iOS 状态机 | `platforms/ios/Fdxmp/EditorModel.swift` | `.smooth` 模式、`autoSmooth()`、三个滑杆更新、`resetSmooth()` |
| iOS UI | `platforms/ios/Fdxmp/RetouchPanelView.swift` | 磨皮面板（自动磨皮 + 强度 / 细节 / 半径 + 建议文案） |
| iOS 滑杆 | `platforms/ios/Fdxmp/CenteredSlider.swift` | `showsSign`（强度类参数不显示「+」） |
| CI | `.github/workflows/ios-ipa.yml` | 打包 BiSeNet-19 + SHA 校验 |
| 工具 | `tools/onnx_check.py`（新增） | 入库前体检：可解析 / 形状 / NaN / 版权 |

## 5. 验证

```powershell
cargo test -p fdxmp-core --lib retouch::          # 16 个（含磨皮 4 个）
cargo check -p fdxmp-core --features ai           # 桌面 AI 路径
cargo check -p fdxmp-ffi --features ai            # FFI
python tools/onnx_check.py models/face_parsing_bisenet19_fp32.onnx   # 随包模型体检
```

真机侧：GitHub Actions「iOS 未签名 IPA」→ 下载 `Fdxmp-unsigned-ipa` → Sideloadly 安装 →
修图 Tab → 磨皮 → 自动磨皮（首次会跑识别，约 1–3s）→ 拖强度 / 细节 / 半径对比。
