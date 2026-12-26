# Debian 与 Launchpad PPA 打包

目前的验证目标为 Ubuntu 26.04（resolute）amd64。仓库不含私钥，脚本和 CI 只生成未签名文件。没有配置公开 PPA 或自动上传。

## 环境与入口

在可信的 Ubuntu 构建机上使用普通用户、Python 3.11 以上、GNU tar、Git、[rustup](https://rust-lang.github.io/rustup/) 和本机 Docker。准备阶段需要访问 crates.io、容器镜像仓库和 Ubuntu 软件源。若已有 Docker，请沿用现有安装。Docker 守护进程的访问权限等同高权限，只在隔离的构建机上运行可信提交。

```bash
sudo apt install git python3 build-essential dpkg-dev tar xz-utils ca-certificates
# 尚未安装 Docker 时，在专用构建机上安装并按本机策略配置访问
sudo apt install docker.io
docker info
rustup update stable
rustup component add --toolchain stable rustfmt clippy
# 手动复核和发布工具
sudo apt install devscripts debhelper lintian sbuild autopkgtest dput gnupg
```

从仓库根目录执行下面的命令。推荐直接用 `check`，它包含生成源码包、解包重建二进制包和安装验证。脚本用 `git archive` 读取 `--ref` 指定的上游文件，默认 HEAD。未提交的上游源码不会进入包。打包文件从当前工作树的明确清单复制，以便在同一上游标签上修订打包规则。生成器会在临时目录重建合成 SYSTEM 并逐字节核对。

```bash
set -o pipefail
mkdir -p dist/logs
./scripts/package check --suite resolute --arch amd64 --ref HEAD 2>&1 | tee dist/logs/check.log
```

输出在 `dist/<系列>/<架构>/<Debian 版本>/`。例如首次测试可使用下列路径。

```bash
out="$PWD/dist/resolute/amd64/0.1.0-1~ppa1~26.04~resolute"
(cd "$out" && sha256sum -c SHA256SUMS)
cat "$out/toolchain.txt"
dpkg-deb --info "$out"/binary/*.deb
dpkg-deb --contents "$out"/binary/*.deb
lintian --pedantic "$out"/source/*.changes "$out"/binary/*.changes
```

也可从下列命令中**选择一个**。同一版本目录存在时脚本拒绝覆盖。做重复性实验可先将旧输出移到独立归档目录。不要覆盖已经签名或上传的文件。

```bash
./scripts/package prepare --suite resolute --ref HEAD
./scripts/package source --suite resolute --ref HEAD
./scripts/package build --suite resolute --ref HEAD
```

- `prepare` 保留两个 orig、清理后的源码树及已经写好工具链的 debian 文件。
- `source` 在通过离线预构建和测试后运行 `dpkg-buildpackage -S -sa -us -uc`，保留 .dsc、两个 orig、.debian.tar.xz、源码 .buildinfo 和 _source.changes。
- `build` 还会从 .dsc 独立解包，执行 `dpkg-buildpackage -b -us -uc`，保留 .deb、调试包、二进制 .changes 和 .buildinfo。
- `check` 另开一次性容器运行 Lintian、检查包内容，安装一个降低版本号的测试副本，再升级到实际包。测试已安装程序、手册、卸载、重新安装及 purge 后模拟备份是否保留。不要在宿主机直接运行内部脚本 `scripts/check-deb`。

## 工具链与依赖

开发通道是 stable。CI 每周、手动、PR 和 main 推送时检查 stable 及从 Cargo.toml 读取的 MSRV。更新 stable 不需要改 rust-version 或 Cargo.lock。平时可直接运行 README 中的 Cargo 命令。

打包时先检查目标容器的系统、代号和 dpkg 架构，再更新该容器的 APT 索引。需要发行版基础仓库、updates 和 security，启用 main 和 universe。可通过 `--image` 指定同系列、同架构、仅使用可信 Ubuntu 源的干净本地镜像。不要用宿主机索引替代。选择步骤如下。

1. 检查默认 rustc、cargo 和版本化候选，排除预发布与低于 MSRV 的版本，按实际稳定版本从高到低尝试。
2. 向临时 control 写入具体编译器和 Cargo 构建依赖。在独立容器用 `apt-get build-dep` 解析并安装，包括编译器所需标准库。核对实际版本，并用无网络的普通用户执行完整构建测试。无合格候选会终止。
3. 生成的 rules 固定此次选择的工具路径。源码包不用 rustup，不需要在 Launchpad 安装依赖前执行脚本。仓库里的 control 和 rules 是生成基础，不能跳过准备阶段直接在未 vendor 的仓库中构建。
4. 新增系列时在对应原生架构的构建机先试 `./scripts/package check --suite noble --arch amd64` 或 `./scripts/package check --suite resolute --arch arm64`。核实目标系列的 GLib 包名、dh-cargo-tools、Rust 和 BlueZ 版本、PPA 支持的系列及架构。通过干净重建和安装验证后，再给 `.github/workflows/debian.yml` 的矩阵增加 suite、arch、runner。上述两个扩展目标尚未验证。

`libglib2.0-0t64` 和 Python 供测试使用。仅诊断时可在解包树内用 `DEB_BUILD_OPTIONS=nocheck DEB_BUILD_PROFILES=nocheck dpkg-buildpackage -b -us -uc`。正常构建并行执行测试。测试子进程在 exec 前会短暂继承其他线程的 flock 描述符，因此测试用读写锁只隔离子进程启动和事务测试实验目录的生命周期。生产事务锁保持非阻塞独占模式。

安装包依赖 bluez（bluetoothd）、systemd（systemctl、busctl）。util-linux 提供 lsblk，是 Essential 包。mount 和 ntfs-3g 为推荐项，提供临时挂载、ntfsls、ntfs-3g.probe 和 mount.ntfs-3g。包不设置特权或执行服务操作。管理员须保护 `/var/lib/bt-bond-sync/transactions/` 中的明文密钥，卸载和 purge 均不删除备份。

## 归档、离线与版权

上游 orig 只包含构建所需的 Git 源文件、README、许可证、锁文件和测试。脚本以独立的 Cargo 目录执行 `cargo vendor --locked --versioned-dirs`，比对包和文件校验值，只裁掉两个 Windows GNU 专用 crate 的导入库及对应链接脚本。详见 [README.source](../debian/README.source)。独立的 orig-vendor 由 dpkg-source 自动展开到 vendor。debhelper 清理时必须保留 Cargo.toml.orig。工具链路径、Cargo 配置、独立缓存、编译输出、路径映射和硬化选项见 [rules](../debian/rules)。

使用 [Ubuntu 的 vendoring 规范](https://ubuntu.com/project/docs/MIR/mir-rust/)中的 dh-cargo-vendored-sources 核对 XS-Vendored-Sources-Rust。dh-cargo 的完整流程假定 debcargo 的 crate 包布局，其 Cargo wrapper 还需要额外环境与 Python。这里直接使用选中的 Cargo 和 --frozen。dh-cargo-built-using 需要额外的 build.rs 标注才能识别源包内编译的 BLAKE3 静态库。这里由 vendored 清单记录内嵌源码，用 dpkg-query 查明外部静态标准库的来源，生成 Static-Built-Using。共享库由 dh_shlibdeps 处理。

归档使用排序、统一权限和属主、单线程 xz 与上游文件最后一次 Git 修改时间。可显式设置 SOURCE_DATE_EPOCH，同一上游版本必须保持一致。正式构建用完整 Git 历史，固定相同上游标签。Debian 构建时间来自 changelog。复用上游版本前将两个 orig 的 SHA256 与首次上传记录逐项比较，有差异先停止并查明原因。

变更依赖时单独提交 Cargo.toml 和 Cargo.lock，例如 `cargo update -p 包名 --precise 目标版本`，然后运行 Rust CI 对应的检查。手工审查新增或变更依赖的步骤如下。

```bash
audit=$(mktemp -d)
CARGO_HOME="$audit/cargo" cargo vendor --locked --versioned-dirs "$audit/vendor"
find "$audit/vendor" -type f \( -iname '*license*' -o -iname 'copying*' -o -iname '*notice*' -o -iname 'authors*' -o -iname 'copyright*' \)
grep -rInEi 'copyright|SPDX-License-Identifier' "$audit/vendor" --exclude='*.a'
```

阅读实际条款、源码头、附加声明和仓库中的归属信息，按 [DEP-5](https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/) 更新 debian/copyright。每个版本应有具体 `vendor/名称-版本/*` 条目，区分可选与同时适用的条款，保留 Unicode 数据和 LLVM 例外文本。上游未署名时不能臆测持有人。脚本检查文件范围、版权及许可字段、引用的许可证段落、锁定校验值和未知二进制文件。自动检查无法判断法律归属，遇到不明条款或预编译文件先停止发布、查证上游并记录结论，再更新清单并重跑 check。

## 独立重建与故障定位

在有构建依赖的干净目标环境内进行离线复核。准备依赖时在一次性环境解包后运行 `apt-get build-dep ./`，完成后关闭网络并切回普通构建用户。以下命令假定 out 是上文的绝对路径。

```bash
mkdir -p dist/rebuild
(cd dist/rebuild && dpkg-source --no-copy -x "$out"/source/*.dsc src &&
 cd src && dpkg-checkbuilddeps && dpkg-buildpackage -b -us -uc && debian/rules clean)
```

使用已为目标系列和架构准备的 sbuild 环境，也可直接在专用构建机上使用 Docker 后端。第二个命令用真实安装包执行 autopkgtest。下列普通镜像需要联网准备依赖。若要全程断网，先准备已安装构建依赖的目标镜像，给 sbuild 补充 `--no-apt-update --no-apt-upgrade --no-apt-distupgrade --autopkgtest-virt-server-opt=--network=none`。autopkgtest 需要含 apt-utils 和运行依赖的镜像。

```bash
sbuild -d resolute --chroot-mode=autopkgtest \
  --autopkgtest-virt-server="$(command -v autopkgtest-virt-docker)" \
  --autopkgtest-virt-server-opt=ubuntu:resolute "$out"/source/*.dsc
autopkgtest --no-built-binaries "$out"/binary/*.deb "$out"/source/*.dsc \
  -- docker --no-init ubuntu:resolute
```

- 工具链不可安装时查看 apt-cache policy、源组件、架构、标准库和 Build-Depends。不要绕过 MSRV。
- 校验失败时重新生成 vendor，核对 Cargo.lock、Cargo.toml.orig 与两个 orig，不能清空文件校验表。
- 测试失败时确认以普通用户运行，支持 openat2、/proc 和文件锁，已安装 Python 和 GLib。无需真实 Windows 分区或蓝牙硬件。
- Lintian 的 E 级问题必须修复。Ubuntu 的 Vendored-Sources-Rust 扩展可能被 Debian Lintian 报为 unknown-field。保留它以支持依赖追踪。手册由打包方提供，显式声明 optional 和 Rules-Requires-Root 便于旧版工具识别。没有添加 overrides。

## 版本、签名与上传

1. 上游版本以 Cargo.toml 为准。新版本同步 Cargo.lock 的本项目条目，检查依赖差异，提交上游变更并按维护流程创建对应的 `vX.Y.Z` 标签。用 `dch --newversion X.Y.Z-1 --distribution UNRELEASED` 建立新条目，首次或同版本修订可用 `dch --edit` 更新变更说明与日期。保留真实身份。打包文件变更单独提交，发布时工作树必须干净。
2. 脚本用模板的上游版本和 Debian 修订号生成目标 changelog。在同一上游版本下按顺序提高 PPA 修订号。上传前在 Launchpad 核实历史版本，包括已删除版本，不可重复使用。首次上传可省略 --previous，后续传入上一次完整版本。下例为打包修订示范。
3. 由维护者验证 Launchpad 账户、联系邮箱和 OpenPGP 公钥，确认有目标 PPA 的上传权限及正确的构建架构。私钥只留在维护者的签名环境。参考 [Launchpad 打包与签名指南](https://ubuntu.com/docs/launchpad/user/how-to/packaging/build-deb-packages-in-launchpad/)。
4. 在维护者本地完成复核后才能签名上传。仅向 PPA 提交源包的 _source.changes，绝不提交二进制 .changes。首次上传使用 -sa 带齐两个 orig。若目标已收录完全相同的 orig，可在 prepare 输出树用 `dpkg-buildpackage -S -sd -us -uc` 重建仅含修订的上传清单。签名会改变 .dsc、.buildinfo 和 .changes 的校验值，需单独保存签名前的清单。

```bash
./scripts/package check --release --ref v0.1.0 --suite resolute --ppa 2 \
  --previous '0.1.0-1~ppa1~26.04~resolute'
out="$PWD/dist/resolute/amd64/0.1.0-1~ppa2~26.04~resolute"
(cd "$out" && sha256sum -c SHA256SUMS)
# 以下仅由持有真实凭据的维护者在发布时执行
read -r -p '已验证的 OpenPGP 指纹 ' fingerprint
read -r -p 'Launchpad 用户或团队名 ' owner
read -r -p '目标 PPA 名称 ' ppa
cd "$out/source"
debsign -k"$fingerprint" ./*_source.changes
dput "ppa:$owner/$ppa" ./*_source.changes
```

按 [PPA 上传说明](https://ubuntu.com/docs/launchpad/user/how-to/packaging/ppa-package-upload/) 检查接收邮件和各架构构建日志。若系列停止接收上传或依赖不再可用，先确认目标配置。修复后用更高版本号重新构建和签名。
