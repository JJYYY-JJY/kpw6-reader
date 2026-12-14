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

### 待测（需要人手点屏）
- `kpw6 touch`：触摸坐标映射、触摸 → 屏幕延迟。
- `kpw6 flip`：翻页手感、预取命中、闪屏策略、残影。
