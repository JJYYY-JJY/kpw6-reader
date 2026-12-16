# kpw6-reader

Kindle Paperwhite 6（Bellatrix4 / MTK HWTCON）上的独立漫画阅读引擎：单个 musl 静态二进制，直写 framebuffer（FBInk），evdev 直读触摸。

当前阶段：**日常可用**——哔咔（在线、离线、下载、搜索、评论、在 Kindle 上登录）和本地漫画（CBZ/ZIP/EPUB/图片文件夹）；
每次改动先过单元测试，再在真机上跑端到端测试（`tools/e2e.py`：假服务器 + 模拟点击 + 截屏）。

## 设备事实（真机实测）

- 2× Cortex-A53（AArch32，32 位内核 5.15），最高 2.0GHz，NEON/VFPv4
- 约 1GB 内存，无 swap
- framebuffer `hwtcon_v2`：1272×1696，stride 1272，8bpp（官方面板 1264×1680）
- 触摸 `event1`（pt_mt），电源键 `event0`（bd71828-pwrkey）——只独占 event1
- `/mnt/us`：ext4（loop）+ FUSE（fsp）；根分区剩约 100MB，`/tmp` 是 64MB 内存盘

## 读哔咔（PicACG，用自己的账号）

接口和签名与 [picacg-qt](https://github.com/tonquer/picacg-qt) 一致。

1. 登录：打开哔咔后在主页点“登录”，用屏幕键盘输邮箱和密码（“符号”键切到符号，⇧ 下一个字母大写，
   “显示”看输入的密码）；令牌过期了，主页和出错的提示里也有“登录”，换账号在设置的“账号”一行。
   主页右上角是账号名，今天还没打卡时后面有“打卡”，点一下就打。也可以在电脑上登录：
   `ssh -t kindle /mnt/us/kpw6/kpw6 pica login`。
   两种都不保存密码、不把它写进日志，只保存令牌（`/mnt/us/kpw6/pica/token`，`pica logout` 删除）。
2. 把 `dist/PicACG.sh` 放进 `/mnt/us/documents/`，图书馆里会出现“哔咔漫画”（需要 KMC 的脚本入口，
   和 kTerm、Jobman 的入口一样）。点开后：
   - 主页：继续阅读、我的收藏、排行榜（24 小时 / 7 天 / 30 天）、分类、最近阅读、退出；
     分类页第一格是“随机本子”（右上角“换一批”）；
   - 设置里“屏蔽分类”：点要屏蔽的分类（变黑），最新、排行榜、分类、搜索、随机里就不再出现（收藏和最近阅读照常）；
   - 列表带封面，点一本看详情和章节；上一页/下一页，或左右滑动；
   - 读过的漫画在每个列表里都写“读到第 N/M 话”；最近阅读右上角“清空”点两次，忘掉最近阅读和读到哪（已下载的不删）；
   - 阅读时点左侧下一页、右侧上一页、顶部中间返回；读完一话自动接下一话；
   - 详情页右上角“评论 N”：看评论（置顶的在最前，一屏放得下几条就几条，翻到底自动加载下一页；点有回复的评论看回复）；
   - 长按页面放大两倍（以按住的地方为中心，看小字）：滑动移动，点一下回到整页；
   - 搜索：屏幕键盘默认打拼音，可以整词打（manhua → 漫画，约 2.9 万个常用词；单字简体在前；
     空格选第一个，‹ › 翻候选），
     “拼音”键切换到字母；也可以点“最近搜过”和“热门”里的词；结果列表和别的列表一样翻页；
   - 没网时，我的收藏、排行榜、最新显示上次取到的第一页（右上角“离线”和时间），点进去能看已下载的；
     Wi-Fi 没连上时出错提示会先说这个；
   - 首页“最新”是全部漫画，新上架的在前；
   - 最新、分类、标签、作者、搜索的列表右上角可以换排序：最新 → 最旧 → 最多爱心 → 最多观看；收藏是最新/最旧；
   - 详情页：收藏/取消收藏、喜欢/取消喜欢；“下载全部”在后台把所有话下到 Kindle（再点一下停止；
     别的漫画正在下时会“排队中”，前一本下完自动开始，再点取消排队）；长按某一话只下载那一话
     （排队等着的话右上角是空心方块），下完的话右上角有个小黑块，
     之后关掉 Wi-Fi 也能读；点作者名看他的其它漫画，点分类/标签看同类；章节多于一屏时右边有“正序/倒序”；
   - 阅读时点页面正中打开菜单：第几页、时间和电量、拖动/点进度条跳页、上一话/下一话、“目录”（全部章节，点哪话读哪话）、前光亮暗；点中间空白关掉；
   - 设置：彩色页、自动色阶、锐化、灰度深浅、抖动、翻页方向、全屏刷新频率、横向跨页（拆成两页 / 整张缩小 / 转 90° 整张看）、长条漫、白边、
     图片质量（原图/高/中/低）、线路（直连/分流 1/分流 2，和命令行 `kpw6 pica net` 是同一个 net.conf），
     点一行换一个选项，存在 `/mnt/us/kpw6/pica/settings.txt`；底部“灰阶测试页”显示 16 级色块、
     四种抖动和四档灰度的渐变对比、亮部/暗部、同心圆和网点，都按阅读时的处理方式画，用来挑设置；
   - 主页“已下载”：缓存里的每本漫画占多大、完整下好几话，总大小和剩余空间；“删除”点两次删掉一本的缓存。
     剩余空间不到 300 MB 时“下载全部”会自己停下；命令行 `kpw6 pica cache [rm 漫画id]` 也能看、能删；
   - 15 分钟不操作自动退出，回到 Kindle 主页；在下载时不算（下载中 Kindle 也不休眠），从下完那一刻起算。
     下载中点“退出”会先提示一次，再点才退出（下载停下，下次点“下载全部”接着下）。
- 边读边下：页面存到 `/mnt/us/kpw6/pica/cache/漫画id/话/`，下载过的章节和漫画详情可以离线看。
  这一话的页面下完后，接着取下一话的页面列表和前 3 页，读完一话翻过去不用等网络。
- 命令行（SSH）也能用：`pica search 关键词`、`fav`、`rank 24h|7d|30d`、`cats`、`cat 分类`、`info 1`、
  `get 漫画 [话|A-B|all]`（先下载），以及
  `sh /mnt/us/kpw6/kpw6-run.sh /mnt/us/kpw6/kpw6 pica read 1 3`。
- 网络：`pica net` 测试连通性；连不上时 `pica net ip=1`（或 `ip=2`）走 picacg-qt 的分流 IP，
  或 `pica net proxy=socks5://电脑IP:端口`。
- 菜单文字用 Kindle 自带字体（STHeiti、TBGothic、code2000），程序里不带字体。
- 支持 JPEG、WebP、PNG 页面。

## 本地漫画

不用账号也能读：用 USB 连上电脑，在 Kindle 盘的根目录建一个 `comics` 文件夹，把 CBZ / ZIP / EPUB
（漫画的 EPUB，比如 KCC 做的：按书里的页序，一页的图片按页面里的顺序）或者图片文件夹（一话一个）拷进去，一个系列可以放进一个文件夹。拔掉 USB 后，在“哔咔漫画”首页点
“本地漫画”：按自然顺序列出（第 2 卷在第 10 卷前面），封面是第一页，记住每本读到哪里；读完一本
（或在阅读菜单里点“下一话”）接着读同一文件夹里的下一本。

## 画质（16 级灰阶）

每页依次：解码 → 裁白边 → 缩放到 1272×1696 → 色阶 → 锐化 → 16 级抖动。默认全开，命令行可关：

- **彩色页转灰**（`--luma` 关）：普通亮度转换会把亮度相同的颜色（红配绿、粉发配蓝天）变成同一种灰。
  彩色 JPEG 额外解码半分辨率的色度，每页在 gray = Y + a·Cb + b·Cr 里挑一组权重，尽量把颜色差保留成灰度差
  （Lu、Xu、Jia 2012 的快速版，裁剪到 0..255 后打分，偏向原亮度）。黑白页（色彩像素不到 1%）原样不动。
- **自动色阶**（`--no-levels` 关）：扫描页的纸常是 230 左右的灰、带噪点，抖动后满屏灰点。
  找到纸色峰的下沿当白、墨色峰的上沿当黑（最多到 32），纸变纯白、墨更黑。彩色页只调白点。
- **锐化**（`--sharpen 0` 关，默认 0.5）：缩小会让线条和文字变软，3×3 反锐化掩模补回来。
- **抖动**（`--dither fs|bn|bayer|none`，默认 fs）：面板只有 16 级灰，中间的灰用黑白点混出来。
  默认误差扩散（Floyd–Steinberg，蛇形扫描），人眼稍微模糊后的误差比蓝噪声低 2.5–3 倍，
  PW6 上每页多 20 ms 左右；蓝噪声、网格可在设置里换回。
- `kpw6 render 文件... --out 目录` 在任何机器上把处理结果存成 PNG，用来比较参数；
  `kpw6 jpeginfo` 看 JPEG 的编码方式。

- **长条漫（webtoon）**：比屏幕高两倍以上的长图按屏幕宽度放大，一屏一屏地切开读；切口尽量落在
  分格之间的空白里，找不到空白就上下重叠一点，免得把字切断。设置里“长条漫”可以关掉（`--no-strip`）。

## 构建

- 先 `git submodule update --init`（vendor/FBInk、vendor/libjpeg-turbo）
- 真机：`cargo kbuild`；主机测试：`cargo test`
- JPEG 解码用 libjpeg-turbo 3.2.1（build.rs 直接编译解码部分 + Arm Neon，不需要 CMake），
  色度只做熵解码（不做 IDCT/上采样）；没有别的解码在跑时，大页由两个核各解一段

## 第三方代码

- rustls + ring（Apache-2.0/ISC/MIT）、ureq、serde_json、png、ab_glyph（MIT/Apache-2.0）、webpki-roots（Mozilla 根证书，CDLA-Permissive-2.0）
- FBInk：GPL-3.0-or-later（静态链接，因此整个二进制按 GPLv3 分发）
- libjpeg-turbo：IJG License + BSD-3-Clause + zlib（见 vendor/libjpeg-turbo/LICENSE.md）。
  This software is based in part on the work of the Independent JPEG Group.
- assets/pinyin.txt（搜索的拼音表）：由 tools/gen_pinyin.py 从 m17n 数据库的 zh-py.mim 生成，
  LGPL-2.1-or-later（AIST）；其中的字表来自 Unicode Unihan 数据库（kMandarin、kHanyuPinlu），按 Unicode 许可。
- assets/pinyin_words.txt（拼音词组）：由 tools/gen_pinyin_words.py 从 libime（fcitx）的 sc.dict 和
  zh_CN.lm.predict 生成，LGPL-2.1-or-later。

## 安全规则

- 只写 `/mnt/us`，不写根分区、`/var/local`，不加开机自启
- 冻结框架后由外层 shell 脚本在 `trap` 中恢复，不依赖程序自身清理
- 不要手动删除 `/etc/upstart/jobman_recovery.conf`（jobman 改过开机链）
