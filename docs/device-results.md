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
- 二进制：908 244 → 1 074 156 字节（+166 KB，+18%，含 12 位有损/16 位无损解码；对比的是分支自己的父提交，
  同一工具链）。
- 两个解码同时跑时（阅读器的预取线程会这样），拆成两半反而更慢：下半段线程要先熵解码上半段来跳过它，
  每页多花约 37% 的 CPU。page_big + page_tall 同时解：拆 242 / 112 ms，不拆 177 / 82 ms，zune 305 / 139 ms。
  所以合并时改成：只有当前没有别的解码在跑时才拆；算术编码的文件不拆（几乎全是熵解码，拆了省不了什么）。
- 试过 `--dct-scale`（在 IDCT 里直接按 M/8 缩小）：page_big 总计 532 → 364 ms，但网点区摩尔纹会变，
  与全尺寸流水线相比 PSNR 只有 23–37 dB；跨页切半后还会选错比例。合并时删掉了这个选项。

### 结论与下一步
- 输入链路和刷新调度已经够快，瓶颈在图像准备：resample（约 180 ms）和有损 WebP 解码（约 650 ms）。
- 不闪屏的翻页可以改用 GL16 或 REAGL（约 205 ms），比 GC16（约 251 ms）快约 45 ms；残影需要肉眼确认。
- 快速连续翻页时预取跟不上：可以同时预取前后两页，或者把预取提前到点下去（Down）的时刻。

## 2026-12-14（优化，无需点屏）

### 图像准备（`kpw6 bench -n 5`，取最好一次，同一次会话内新旧二进制对比）

| 页面 | 步骤 | 优化前 | 优化后 |
| --- | --- | --- | --- |
| page_tall.jpg（1800×2560） | resample | 182.6 ms | 22.4 ms |
| | crop | 15.7 ms | 3.2 ms |
| | quantize | 14.1 ms | 2.4 ms |
| | 总计 | 368.7 ms | 185.7 ms |
| page_big.jpg（2700×3840） | resample | 280.4 ms | 46.7 ms |
| | 总计 | 678.4 ms | 392.9 ms |
| spread.jpg（3600×2560） | 总计 | 575.8 ms | 367.0 ms（切成 2 页） |
| dark.jpg | 总计 | 259.6 ms | 80.8 ms |

峰值 RSS 从 12–20 MB 降到 7.5–15.4 MB（缩放不再分配整页大小的中间缓冲）。剩下的大头是解码：
JPEG 140–305 ms，有损 WebP 约 650 ms。

做法与踩坑：
- 缩放改为 C 写的 NEON 内核（`src/img/simd.c`）。Rust 1.100 的 ARM NEON intrinsics 仍未稳定，
  LLVM 也不会自动向量化横向点积。整数运算与原实现完全相同，结果逐位一致；
  设备上用 `kpw6 selftest` 对照标量实现验证，31/31 通过。
- zig 0.17 的 LLVM 会把“非对齐 `vld1_u8` + `vmovl`”合并成扩展加载，再拆成两次标量读并经栈中转；
  用 memcpy 加空 asm 屏障即可恢复成单条 `vld1.8`。
- 横向改为 8 行一组：先在寄存器里做 8×8 转置，每个抽头一条 `vmlal_lane` 同时算 8 行。
  A53 的硬件预取跟不上 8 路交错读，转置时手动向前预取 128 字节后，耗时从 49 ms 降到 14.5 ms。
- 满载时 CPU 频率是 2 GHz（`scaling_cur_freq`），慢不是因为降频。

### 跨页与 `kpw6 sim`（不画屏、不读触摸）
- 横图（宽 > 高）在中缝处切成两页，两半各自裁边，RTL 时先显示右半。
- `sim` 用脚本代替点按驱动阅读器，屏幕刷新用 250 ms 的 sleep 代替。
  5 个文件中途含一张跨页，每次翻页前停 800 ms：10 次翻页全部命中缓存，顺序为
  1 → 2.1 → 2.2 → 3 → 4 → 5，再原路返回；峰值 RSS 21 MB。
- 停顿为 0（连续快翻）时，6/10 次要等预取：等待 90–700 ms，最慢的是有损 WebP。

### CBZ / 目录、预取两页、阅读进度
- `book_stored.cbz` / `book_deflate.cbz`（5 页，文件名 10、2、1、9、20 + 一个 info.txt）按自然顺序
  1 → 2 → 9 → 10 → 20 打开，info.txt 被跳过。CRC32 用 A53 的硬件指令：存储方式读 page_big
  42.6 ms（普通文件 39.3 ms），deflate 多约 35 ms。sim 翻 8 次全部命中缓存。
- 预取从前方 1 页改为前方 2 页（加后方 1 页）。12 个文件、13 次向前翻，总等待（一页 → 两页）：

| 每次翻页前停顿 | 0 ms | 150 ms | 300 ms | 500 ms | 800 ms |
|---|---|---|---|---|---|
| 预取 1 页 | 3572 ms | 2176 ms | 1094 ms | 377 ms | 174 ms |
| 预取 2 页 | 1246 ms | 738 ms | 285 ms | 164 ms | 177 ms |

  峰值 RSS 19.7 → 30.5 MB。
- `flip` 每翻一页把位置写到 `/mnt/us/kpw6/progress.txt`（先写临时文件、fsync、再 rename 覆盖），
  下次打开同一本书从原处继续；在 vfat 的 /mnt/us 上验证 rename 覆盖正常。
- 损坏/截断的 CBZ（3000 次随机变异）和图片（每种约 150–1500 次）只会报错，不会 panic。

### 合并 libjpeg-turbo + libwebp 之后（main 9176a93，`kpw6 bench -n 5`，取最好一次）

| 文件 | decode 前 → 后 | 总计 前 → 后 |
|---|---|---|
| page_tall.jpg | 139.4 → 62.1 ms | 185.9 → 108.2 ms |
| page_big.jpg | 304.7 → 129.3 ms | 398.8 → 224.2 ms |
| spread.jpg（切成 2 页） | 276.9 → 121.3 ms | 371.5 → 214.6 ms |
| dark.jpg | 39.7 → 25.4 ms | 80.8 → 67.4 ms |
| page_tall.webp（有损） | 649.5 → 206.4 ms | 689.8 → 247.8 ms |
| page_tall_lossless.webp | 180.6 → 108.4 ms | 210.7 → 138.0 ms |

- 两种 WebP 的解码结果与纯 Rust 的 image-webp 逐位相同（`bench --hash` 与 `--webp-ref` 的 FNV 哈希一致）。
- `selftest` 31/31 通过。二进制 1 023 772 → 1 362 468 字节（静态、非 PIE）。
- sim 混合 12 个 JPEG/WebP 文件、13 次向前翻，总等待（合并前 → 后）：
  停 0 ms 1165 → 518 ms，150 ms 550 → 335 ms，300 ms 282 → 195 ms（最差一次 143 → 35 ms）。

### PicACG 在线阅读（`kpw6 pica`，PW6 走 Wi-Fi）
- 不登录的连通性测试（`pica net`）：Kindle 直连 picaapi.picacomic.com，TLS（rustls + ring，内置根证书）正常，
  签名被接受（无令牌时返回 401；签名错误时服务器返回空的 “success”）；图片服务器 s3 / storage-b 可达。
  整个命令约 1 s。主机上两条分流线路（104.21.91.145、188.114.98.153）也都可用。
- 完整阅读流程用电脑上的假服务器测（签名校验与真服务器一致，限速 4 MB/s，12 页 JPEG/WebP 共 21.7 MB）：
  `pica sim` 每次翻页前停 500 ms，12 次翻页总等待 309 ms（首页冷启动 699 ms）；每页只下载一次；
  第二次打开从上次的页继续；删掉令牌、服务器不可达时，已缓存的章节可以离线读。峰值 RSS 42 MB。
- 二进制 1 362 468 → 2 750 628 字节（TLS、证书库、HTTP、JSON、PNG）。
- 真实账号（用户本人在终端登录）：`pica me`、`rank 24h`、`info` 正常；`pica sim` 读一话 68 页（JPEG）：
  首页冷启动 1553 ms（取页面列表 + 下载 + 解码），之后每次翻页前停 800 ms，10 次翻页全部命中缓存，
  总等待 403 ms；峰值 RSS 60 MB。退出时被打断的后台下载会留下 `.tmp` 残片，下次打开该话时清理。

### 哔咔屏幕界面（图书馆入口“哔咔漫画”，`kpw6 pica ui`）
- 用户从图书馆点开：KMC 的脚本入口启动 `dist/PicACG.sh`，脱离启动器、等 2 s，再经 kpw6-run.sh 接管；
  退出后屏幕和主页正常恢复。
- 一次实际使用（约 66 s）：排行榜 30 天 → 详情 → 读第 1 话（92 页）→ 返回 → 再读，从上次的页继续，
  12 次翻页全部命中预取 → 返回 → 排行榜 24 小时 → 退出。首页冷启动 677 ms（取页面列表 + 下载 + 解码），
  之后每页 ready 0 ms，刷新 252 ms；阅读时 RSS 55 MB。
- `pica shot` 在 PW6 上用真实数据画各画面（不画屏）：主页 0.7 s，排行榜（40 本）1.7 s；
  6 张封面原图共 2.2 MB，两个线程解码，大封面单张解码峰值约 27 MB。
- 列表接口里的封面是图片代理地址，直接请求会 401/404；路径最后一段是原图 URL 的 base64，改请求原图后 200。

