# kpw6-reader

Kindle Paperwhite 6（Bellatrix4 / MTK HWTCON）上的独立漫画阅读引擎：单个 musl 静态二进制，直写 framebuffer（FBInk），evdev 直读触摸。

当前阶段：**验证骨架**——在真机上确认 FBInk、屏幕/触摸独占、解码与刷新耗时。

## 设备事实（真机实测）

- 2× Cortex-A53（AArch32，32 位内核 5.15），最高 2.0GHz，NEON/VFPv4
- 约 1GB 内存，无 swap
- framebuffer `hwtcon_v2`：1272×1696，stride 1272，8bpp（官方面板 1264×1680）
- 触摸 `event1`（pt_mt），电源键 `event0`（bd71828-pwrkey）——只独占 event1
- `/mnt/us`：ext4（loop）+ FUSE（fsp）；根分区剩约 100MB，`/tmp` 是 64MB 内存盘

## 构建

- 先 `git submodule update --init`（vendor/FBInk、vendor/libjpeg-turbo）
- 真机：`cargo kbuild`；主机测试：`cargo test`
- JPEG 解码用 libjpeg-turbo 3.2.1（build.rs 直接编译解码部分 + Arm Neon，不需要 CMake），
  色度只做熵解码（不做 IDCT/上采样），大页由两个核各解一段；`--dct-scale` 可在 IDCT 里直接缩小大页
  （主要省 crop/resample；网点区的摩尔纹与全尺寸结果不同，PSNR 只有 23–37 dB，默认关闭）

## 第三方代码

- FBInk：GPL-3.0-or-later（静态链接，因此整个二进制按 GPLv3 分发）
- libjpeg-turbo：IJG License + BSD-3-Clause + zlib（见 vendor/libjpeg-turbo/LICENSE.md）。
  This software is based in part on the work of the Independent JPEG Group.

## 安全规则

- 只写 `/mnt/us`，不写根分区、`/var/local`，不加开机自启
- 冻结框架后由外层 shell 脚本在 `trap` 中恢复，不依赖程序自身清理
- 不要手动删除 `/etc/upstart/jobman_recovery.conf`（jobman 改过开机链）
