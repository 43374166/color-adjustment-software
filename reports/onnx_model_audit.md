# ONNX 模型体检报告（2026-11-30）

命令：`python tools/onnx_check.py onnxs/MODEL__301__1033.onnx onnxs/MODEL__601__1033.onnx onnxs/MODEL__701__1033.onnx`
环境：onnx 1.23.2 / onnxruntime 1.29.0 / Python 3.12.9（Windows）

结论：**三个都不可用**（3 个全部不合格），因此不随包、不入库。
来源核对：与 `Portraiture5.8bf` 的 `MODEL/301、601、701` 资源逐字节一致（SHA-256 相同），
损坏在源文件内部；`MODEL__701__1033.onnx` 元数据为 `copyright 2024 Imagenomic LLC`，
`301/601` 为 YOLOv8 系（Ultralytics AGPL-3.0）检测网络。详见 `docs/SKIN_SMOOTH.md` §3.2。

---

## 原始输出

```text
========================================================================
onnxs\MODEL__301__1033.onnx
  大小：12,080,616 字节
  [失败] 不是合法的 ONNX 文件：Error parsing message with type 'onnx.ModelProto': Wire format was corrupt
        常见原因：文件被截断 / 前 N 字节被替换 / 加密后的受保护模型。
========================================================================
onnxs\MODEL__601__1033.onnx
  大小：20,845,274 字节
  [失败] 不是合法的 ONNX 文件：Error parsing message with type 'onnx.ModelProto': Wire format was corrupt
        常见原因：文件被截断 / 前 N 字节被替换 / 加密后的受保护模型。
========================================================================
onnxs\MODEL__701__1033.onnx
  大小：8,257,655 字节
  ir=6 producer='pytorch' '1.12.1'
  opset=[('ai.onnx', 11)]
  元数据：{'copyright 2024': 'Imagenomic LLC. All rights reserved', 'date': '2024-11-11T16:54:47.530971'}
  输入：
    input: float32 [batch_size, 3, 512, 512]
  输出：
    output: float32 [batch_size, 4, 512, 512]
  算子：175 个节点 / 7 种：[('Relu', 73), ('Conv', 71), ('Add', 17), ('BatchNormalization', 5), ('MaxPool', 3), ('Concat', 3), ('ConvTranspose', 3)]
  [提示] 输入 input 的 batch 是动态的（导出时能否固定 1 由加载器决定）
  [失败] 权重里有 NaN / Inf（输出会全 NaN）：
    encoder.layers.11.conv3x1_2.weight [128, 128, 3, 1] → 35 个非法值
    encoder.layers.14.conv3x1_1.weight [128, 128, 3, 1] → 56 个非法值
    decoder.layers.0.conv.weight [128, 64, 3, 3] → 8 个非法值
    onnx::Conv_587 [128, 128, 1, 3] → 9 个非法值
  结论：不合格
========================================================================
共 3 个模型，通过 0 个，不合格 3 个

```

## 补充验证（本机 onnxruntime，模型 701）

输入 `1×3×512×512` 的人像缩放图，三种输入尺度（0..1 / −1..1 / 0..255）推理输出**全部为 NaN**
（4 个通道均为 100% NaN），与权重里的 NaN / ±3.4e38 一致——模型即使能加载也只会输出坏图。