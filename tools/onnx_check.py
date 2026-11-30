#!/usr/bin/env python3
"""ONNX 模型体检（入库 / 随包前先跑一遍）。

用法：
    python tools/onnx_check.py path/to/model.onnx [more.onnx ...]

检查项：
  1. 能不能当 ONNX ModelProto 解析（文件头是否被截断 / 加密 / 改坏）；
  2. 输入输出的名字、形状、数据类型（是否带动态 batch，能否直接喂 1 张图）；
  3. 算子清单与 opset（ONNX Runtime / CoreML 是否支持）；
  4. 权重里有没有 NaN / Inf（权重坏了输出会全 NaN，且不报错）；
  5. 元数据里的版权 / 导出信息（确认来源与许可证）。

退出码：全部通过 0；任一模型不合格 1。

依赖：`python -m pip install onnx numpy`（检查 4 需要 numpy，onnx 自带）。
"""

import sys
from collections import Counter

try:
    import onnx
    from onnx import numpy_helper
except ImportError:  # pragma: no cover - 环境缺依赖时给出可执行的提示
    print("缺少依赖：python -m pip install onnx numpy")
    sys.exit(2)

DTYPES = {
    1: "float32",
    2: "uint8",
    3: "int8",
    6: "int32",
    7: "int64",
    9: "bool",
    10: "float16",
    11: "float64",
    12: "uint32",
    13: "uint64",
}


def describe(value_info) -> str:
    tensor = value_info.type.tensor_type
    dims = []
    for dim in tensor.shape.dim:
        if dim.HasField("dim_value"):
            dims.append(str(dim.dim_value))
        elif dim.dim_param:
            dims.append(dim.dim_param)
        else:
            dims.append("?")
    return (
        f"{value_info.name}: {DTYPES.get(tensor.elem_type, tensor.elem_type)} "
        f"[{', '.join(dims)}]"
    )


def check(path: str) -> bool:
    print("=" * 72)
    print(path)
    try:
        with open(path, "rb") as handle:
            raw = handle.read()
    except OSError as err:
        print(f"  [失败] 读不到文件：{err}")
        return False
    print(f"  大小：{len(raw):,} 字节")

    # 1) 解析
    try:
        model = onnx.load_from_string(raw)
    except Exception as err:  # noqa: BLE001 - onnx 的解析异常类型不稳定
        print(f"  [失败] 不是合法的 ONNX 文件：{err}")
        print("        常见原因：文件被截断 / 前 N 字节被替换 / 加密后的受保护模型。")
        return False

    graph = model.graph
    print(f"  ir={model.ir_version} producer={model.producer_name!r} {model.producer_version!r}")
    print(f"  opset={[(item.domain or 'ai.onnx', item.version) for item in model.opset_import]}")
    meta = {item.key: item.value for item in model.metadata_props}
    if meta:
        print(f"  元数据：{meta}")
    print("  输入：")
    for item in graph.input:
        print(f"    {describe(item)}")
    print("  输出：")
    for item in graph.output:
        print(f"    {describe(item)}")
    ops = Counter(node.op_type for node in graph.node)
    print(f"  算子：{len(graph.node)} 个节点 / {len(ops)} 种：{ops.most_common(8)}")

    ok = True
    # 2) 输入形状（推理端一般固定 1 张图）
    for item in graph.input:
        dims = item.type.tensor_type.shape.dim
        if dims and dims[0].dim_param and not dims[0].dim_value:
            print(f"  [提示] 输入 {item.name} 的 batch 是动态的（导出时能否固定 1 由加载器决定）")

    # 3) 权重里的 NaN / Inf
    try:
        import numpy as np

        broken = []
        for initializer in graph.initializer:
            array = numpy_helper.to_array(initializer)
            if array.size and not np.isfinite(array).all():
                bad = int((~np.isfinite(array)).sum())
                broken.append((initializer.name, array.shape, bad))
        if broken:
            ok = False
            print("  [失败] 权重里有 NaN / Inf（输出会全 NaN）：")
            for name, shape, bad in broken[:10]:
                print(f"    {name} {list(shape)} → {bad} 个非法值")
        else:
            print("  权重：全部有限")
    except ImportError:
        print("  [跳过] 没有 numpy，未检查权重是否含 NaN")

    # 4) 版权 / 来源
    copyright_text = meta.get("copyright", "") + meta.get("license", "")
    if copyright_text:
        print(f"  [注意] 版权 / 许可信息：{copyright_text}")
    for key in ("author", "description", "task", "names"):
        if key in meta:
            print(f"  {key}: {meta[key]}")

    print(f"  结论：{'通过' if ok else '不合格'}")
    return ok


def main() -> int:
    if len(sys.argv) < 2:
        print(__doc__)
        return 2
    results = [check(path) for path in sys.argv[1:]]
    print("=" * 72)
    print(f"共 {len(results)} 个模型，通过 {sum(results)} 个，不合格 {len(results) - sum(results)} 个")
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
