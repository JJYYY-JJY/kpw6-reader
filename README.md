# kpw6-reader

Kindle Paperwhite 6（Bellatrix4 / MTK HWTCON）上的独立漫画阅读引擎：单个 musl 静态二进制，直写 framebuffer（FBInk），evdev 直读触摸。

当前阶段：**验证骨架**——在真机上确认 FBInk、屏幕/触摸独占、解码与刷新耗时。

## 设备事实（真机实测）

- 2× Cortex-A53（AArch32，32 位内核 5.15），最高 2.0GHz，NEON/VFPv4
- 约 1GB 内存，无 swap
- framebuffer `hwtcon_v2`：1272×1696，stride 1272，8bpp（官方面板 1264×1680）
- 触摸 `event1`（pt_mt），电源键 `event0`（bd71828-pwrkey）——只独占 event1
- `/mnt/us`：ext4（loop）+ FUSE（fsp）；根分区剩约 100MB，`/tmp` 是 64MB 内存盘

## 读哔咔（PicACG，用自己的账号）

在电脑上通过 SSH 操作，接口和签名与 [picacg-qt](https://github.com/tonquer/picacg-qt) 一致：

```sh
ssh -t kindle /mnt/us/kpw6/kpw6 pica login 你的邮箱     # 输入密码（不回显），只保存令牌
ssh kindle /mnt/us/kpw6/kpw6 pica search 关键词          # 也可以 fav（收藏）、rank 24h|7d|30d
ssh kindle /mnt/us/kpw6/kpw6 pica info 1                 # 列表里的第 1 本：详情和章节
ssh kindle sh /mnt/us/kpw6/kpw6-run.sh /mnt/us/kpw6/kpw6 pica read 1 3 --secs 1800   # 读第 3 话
```

- 边读边下：页面下载到 `/mnt/us/kpw6/pica/cache/漫画id/话/`，阅读器提前处理后面两页，后台另有两个线程按顺序下载。
  下载完的章节可以离线读；`pica get 漫画 [话|A-B|all]` 可以先整本下载。
- `read` 不写话号时，接着读上次那一话；同一话会回到上次的页。
- 网络：`pica net` 测试连通性；连不上时可以用 `pica net ip=1`（或 `ip=2`）走 picacg-qt 的分流 IP，
  也可以用 `pica net proxy=socks5://电脑IP:端口`（例如在通过 USB 连接的电脑上跑代理）。
- 密码不会保存；令牌存在 `/mnt/us/kpw6/pica/token`（USB 存储区，插电脑时可见），`pica logout` 删除。
- 支持 JPEG、WebP、PNG 页面。

## 构建

- 先 `git submodule update --init`（vendor/FBInk、vendor/libjpeg-turbo）
- 真机：`cargo kbuild`；主机测试：`cargo test`
- JPEG 解码用 libjpeg-turbo 3.2.1（build.rs 直接编译解码部分 + Arm Neon，不需要 CMake），
  色度只做熵解码（不做 IDCT/上采样）；没有别的解码在跑时，大页由两个核各解一段

## 第三方代码

- rustls + ring（Apache-2.0/ISC/MIT）、ureq、serde_json、png（MIT/Apache-2.0）、webpki-roots（Mozilla 根证书，CDLA-Permissive-2.0）
- FBInk：GPL-3.0-or-later（静态链接，因此整个二进制按 GPLv3 分发）
- libjpeg-turbo：IJG License + BSD-3-Clause + zlib（见 vendor/libjpeg-turbo/LICENSE.md）。
  This software is based in part on the work of the Independent JPEG Group.

## 安全规则

- 只写 `/mnt/us`，不写根分区、`/var/local`，不加开机自启
- 冻结框架后由外层 shell 脚本在 `trap` 中恢复，不依赖程序自身清理
- 不要手动删除 `/etc/upstart/jobman_recovery.conf`（jobman 改过开机链）
