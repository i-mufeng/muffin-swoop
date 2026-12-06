"""生成 GB2312 + ASCII + 常用标点的码位表，用 pyftsubset 把本机安装的阿里巴巴普惠体 Regular 子集化到 assets/fonts/；
另把 Bold 字重只抽出侧栏字标「Swoop」用到的字母，单独生成一个几 KB 的字标字体。
用法：python scripts/make_font_subset.py [输出目录] [字体目录]（需要 fonttools：pip install fonttools）。
字体目录默认按系统查找：macOS ~/Library/Fonts，Windows %LOCALAPPDATA%/Microsoft/Windows/Fonts，Linux ~/.local/share/fonts；也可用环境变量 SWOOP_FONT_DIR。"""
import os
import subprocess
import sys

def default_font_dir():
    if sys.platform == "darwin":
        return os.path.expanduser("~/Library/Fonts")
    if sys.platform == "win32":
        return os.path.join(os.environ.get("LOCALAPPDATA", ""), "Microsoft", "Windows", "Fonts")
    return os.path.expanduser("~/.local/share/fonts")


out_dir = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(__file__), "..", "assets", "fonts")
font_dir = sys.argv[2] if len(sys.argv) > 2 else os.environ.get("SWOOP_FONT_DIR") or default_font_dir()
src = os.path.join(font_dir, "AlibabaPuHuiTi-3-55-Regular.otf")
brand_src = os.path.join(font_dir, "AlibabaPuHuiTi-3-85-Bold.otf")
for font in (src, brand_src):
    if not os.path.isfile(font):
        sys.exit(f"找不到字体文件 {font}；把字体目录作为第二个参数传入，或设置 SWOOP_FONT_DIR")
os.makedirs(out_dir, exist_ok=True)
out = os.path.join(out_dir, "AlibabaPuHuiTi-3-55-Regular.subset.otf")

cps = set()
# ASCII 可见字符
cps.update(range(0x20, 0x7F))
# Latin-1 补充 + 常见符号（©、°、×、÷、…）
cps.update(range(0xA0, 0x100))
# 通用标点、箭头、数学、几何、Mac 键盘符号（⌘ ⇧ ⌥ ↩ ⎋）
cps.update(range(0x2000, 0x2070))
cps.update([0x2190, 0x2191, 0x2192, 0x2193, 0x21A9, 0x2318, 0x21E7, 0x2325, 0x238B, 0x2303, 0x2713, 0x2714, 0x2716, 0x2717, 0x25CF, 0x25CB, 0x2022, 0x2026, 0x00B7])
# CJK 标点、全角形式
cps.update(range(0x3000, 0x3040))
cps.update(range(0xFF00, 0xFFEF))
# GB2312 全部汉字（区位 16-87 区）
for hi in range(0xB0, 0xF8):
    for lo in range(0xA1, 0xFF):
        try:
            ch = bytes([hi, lo]).decode("gb2312")
        except UnicodeDecodeError:
            continue
        cps.add(ord(ch))

unicodes_path = os.path.join(out_dir, "unicodes.txt")
with open(unicodes_path, "w", encoding="utf-8") as f:
    f.write("\n".join(f"U+{cp:04X}" for cp in sorted(cps)))

cmd = [
    "pyftsubset",
    src,
    f"--unicodes-file={unicodes_path}",
    f"--output-file={out}",
    "--layout-features=kern,liga,locl",
    "--no-hinting",
    "--desubroutinize",
    "--name-IDs=0,1,2,3,4,5,6,13,14",
    "--drop-tables+=DSIG",
]
subprocess.run(cmd, check=True)
os.remove(unicodes_path)
print(f"codepoints={len(cps)} output={out} size={os.path.getsize(out)}")

# 侧栏字标：Bold 字重，只含 "Swoop" 的字母
brand_out = os.path.join(out_dir, "AlibabaPuHuiTi-3-85-Bold.brand.otf")
subprocess.run(
    [
        "pyftsubset",
        brand_src,
        "--text=Swoop",
        f"--output-file={brand_out}",
        "--layout-features=kern",
        "--no-hinting",
        "--desubroutinize",
        "--name-IDs=0,1,2,3,4,5,6,13,14",
        "--drop-tables+=DSIG",
    ],
    check=True,
)
print(f"brand output={brand_out} size={os.path.getsize(brand_out)}")
