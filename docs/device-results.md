# PW6 真机实测记录

设备：Kindle PW6（0xE23，Sangria on Bellatrix4），FW 5.20.1.0.2，CPU 调速器 ondemand（600 MHz–2 GHz）。
二进制：`cargo kbuild`（rustc 1.100.1 + zig 0.17.1 + cargo-zigbuild 0.25.0），静态链接，约 0.9 MB，含 NEON。

## 2026-12-14

### FBInk / 触摸（`kpw6 info`）
- FBInk bab62e9 识别为 PaperWhite 6，MTK=true，Eclipse 波形=true，`can_wait_for_submission`=true。
- view 1272×1696，origin (0,0)，vert_offset 0，stride 1272，8bpp，fb_len 4314624，rota 0，未反色。
- 触摸 `pt_mt` = /dev/input/event1，x 0..1271，y 0..1695（与屏幕 1:1，无 swap/mirror），EVIOCSCLOCKID 单调时钟可用。

### 屏幕独占（`ownership-test.sh`，用设备自带 fbink 画标记后每 5 s 校验 fb）
| 场景 | 时长 | fb 被他人改写次数 |
|---|---|---|
| 框架正常运行（对照） | 30 s | 1 |
| 经 kpw6-run.sh 接管 | 60 s | 0 |

退出后 statusbar 重新运行、awesome/volumd 恢复（S 状态）、锁已释放、回到主页。

### 解码 + 流水线（`kpw6 bench -n 3`，取最好一次，目标 1272×1696，蓝噪声 + tent）
| 文件 | 源尺寸 | decode | crop | resample | quantize | 总计 |
|---|---|---|---|---|---|---|
| page_tall.jpg | 1800×2560 | 141 ms | 15 ms | 182 ms | 14 ms | 369 ms |
| page_big.jpg | 2700×3840 | 304 ms | 49 ms | 284 ms | 14 ms | 684 ms |
| spread.jpg | 3600×2560 | 278 ms | 30 ms | 234 ms | 8 ms | 573 ms |
| dark.jpg | — | 41 ms | 1 ms | 204 ms | 15 ms | 263 ms |
| page_tall.webp（有损） | 1800×2560 | 651 ms | 16 ms | 187 ms | 14 ms | 883 ms |
| page_tall_lossless.webp | 1800×2560 | 184 ms | 16 ms | 184 ms | 14 ms | 401 ms |

峰值 RSS 12–33 MB。主机（x86_64）上同一流水线约快 15–20 倍，其中 resample 约快 21 倍，是首要优化点（定点 u16 中间缓冲，疑似向量化不佳）。有损 WebP 解码最慢。

### 刷新耗时（`kpw6 sweep`，从白屏到整页，提交 → 完成）
| 波形 | 全屏 complete | 小区域（1/4 宽 × 1/5 高）complete |
|---|---|---|
| GC16 | 251 ms | 251 ms |
| GL16 | 205 ms | 204 ms |
| REAGL（FULL） | 204 ms | 204 ms |
| REAGLD（FULL） | 134 ms | 115 ms |
| GCK16 | 251 ms | 251 ms |
| DU4 | 134 ms | 134 ms |
| DU | 134 ms | 134 ms |
| A2 | 99 ms | 99 ms |
| DUNM | 134 ms | 134 ms |
| AUTO | 204 ms | 252 ms |
| GC16 + flash | 239 ms | 251 ms |

提交耗时 4–18 ms。全屏与小区域的 GL16 时间相同，说明全屏 GL16 未必被升级成 REAGL，或两者本就同速；GC16 闪与不闪耗时相同。单页翻页预计约 0.4 s 准备 + 0.2–0.25 s 刷新（有预取时只剩刷新）。

### 触摸（`kpw6 touch --secs 40`，经 kpw6-run.sh，EVIOCGRAB）
- 约 40 次点按/短划，每个 Down 都有对应的 Up（最后一次因 40 s 到时没等到 Up），没有多余的 Down/Up。
- 四角实测 raw = view：左上 (31,105)、右上 (1215,118)、左下 (48,1595)、右下 (1204,1614)、中心 (613,816)。坐标 1:1，无需交换或镜像。
- 触摸 → 屏幕完成（从内核事件时间戳到 DU 刷新完成）：133.5–146.7 ms，典型 134 ms。DU 刷新本身约 134 ms，
  所以读事件、映射、填充、提交合计不到 1 ms（不含触控芯片自身的扫描延迟）。

### 翻页（`kpw6 flip`，6 页，RTL，GC16 + 每 8 页或离开暗页时闪屏）
- 缓存命中：总耗时 257–269 ms，几乎全是 GC16 刷新（约 251 ms）。
- 预取未完成就点下一页：要等 300–800 ms 准备时间（spread.jpg 和有损 WebP 最慢），再加约 251 ms 刷新。
- 冷启动或反向缓存未命中：准备 350–400 ms，再加约 251 ms。
- 闪屏策略生效：离开 dark.jpg（898‰）回到 238‰ 的页面时闪屏，另外按计数每 8 页闪一次。
- 顶部中间点按可正常退出；峰值 RSS 39.9 MB；包装脚本正常恢复主页和状态栏。

### JPEG 解码换成 libjpeg-turbo 3.2.1 + Neon（`kpw6 bench -n 5`，同一次会话先跑 main 的二进制）
zune-jpeg（无 Arm SIMD）换成 vendored libjpeg-turbo：只把 Y 分量解成像素（色度只做熵解码），
Neon IDCT，大于 1 Mpx 的单扫描文件由两个核各解一段（下半段的线程先只做熵解码跳过上半段，
结果与单线程逐位相同）。

| 文件 | zune-jpeg | 新（两线程，默认） | 新（单线程） | 单线程且关 Neon（`JSIMD_FORCENONE=1`） |
|---|---|---|---|---|
| page_tall.jpg 1800×2560 | 142 ms | 64 ms（2.2×） | 79 ms | 128 ms |
| page_big.jpg 2700×3840 | 308 ms | 136 ms（2.3×） | 180 ms | 276 ms |
| spread.jpg 3600×2560 | 280 ms | 124 ms（2.3×） | 163 ms | — |
| dark.jpg | 42 ms | 25 ms | 34 ms | — |

- 关掉 Neon 后明显变慢，说明运行时确实走 Neon（`jsimd_idct_islow_neon` 等已链接进二进制；
  `__ARM_NEON__` 编译期为真，`jpeg_simd_cpu_support()` 直接返回 Neon，不读 /proc/cpuinfo）。
- 熵解码约占单线程解码时间的 57%，这部分没有 SIMD，所以单核只快约 1.75×。
- 与 zune-jpeg 全尺寸灰度输出相比：测试页和另外 9 个 PIL 生成的大图（基线/渐进、4:2:0/4:2:2/4:4:4/灰度、
  奇数尺寸，`tools/gen_jpeg_fixtures.py --corpus`）最大差 1，PSNR 66–77 dB。
- 二进制（main 同一工具链重编）1 007 180 → 1 074 156 字节（+67 KB，含 12 位有损/16 位无损解码）。

`--dct-scale`（DCT 域缩小，只用 ≤5/8：6/8、7/8 的 IDCT 没有 Neon，比全尺寸解得还慢；
page_big 在 8/7/6/5/4/3 下分别 135/190/150/134/116/110 ms）：

| 文件 | 比例 | decode | crop | resample | 总计（默认 → `--dct-scale`） |
|---|---|---|---|---|---|
| page_big.jpg | 5/8 | 133 ms | 15 ms | 168 ms | 532 → 364 ms |
| spread.jpg | 4/8 | 101 ms | 7 ms | 103 ms | 422 → 250 ms |

省下的主要是 crop/resample；解码本身最多快约 15%。但网点区的摩尔纹会变：与全尺寸流水线
（autocrop + tent 缩到 1272×1696）相比 PSNR 只有 23–37 dB，达不到 38 dB；用精确的面积平均先缩到
同一尺寸再走流水线也只有 22–33 dB，所以这是两步缩放本身的问题，不是 IDCT 的问题。因此默认关闭。

### 结论与下一步
- 输入链路和刷新调度已经够快，瓶颈在图像准备：resample（约 180 ms）和有损 WebP 解码（约 650 ms）。
- 不闪屏的翻页可以改用 GL16 或 REAGL（约 205 ms），比 GC16（约 251 ms）快约 45 ms；残影需要肉眼确认。
- 快速连续翻页时预取跟不上：可以同时预取前后两页，或者把预取提前到点下去（Down）的时刻。
