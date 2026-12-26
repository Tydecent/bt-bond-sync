# bt-bond-sync

在 Windows 和 Ubuntu 双系统之间切换时，蓝牙键鼠可能需要重新配对。重新配对会更新设备保存的密钥，另一个系统里的旧配对就可能失效。

**bt-bond-sync 在 Ubuntu 中运行，将 Windows 已有的蓝牙配对导入 BlueZ。** 两个系统使用同一块蓝牙适配器时，可以让 Ubuntu 沿用设备在 Windows 中保存的配对。工具只读访问 Windows，支持经典蓝牙（Classic）、低功耗蓝牙（BLE）和双模设备。日常导入按编号选择设备，无需手动复制密钥或填写 MAC 地址。

## 安装

目标环境为使用 systemd 和 BlueZ 的 Ubuntu，内核需提供 Linux 5.6 引入的 `openat2`，并挂载 `/proc`。写入支持 **BlueZ 5.55、5.64、5.72、5.83、5.85、5.88**。可先运行 `bluetoothd --version` 核对版本。

### 从源码安装

在已安装 [rustup](https://rustup.rs/) 的环境中，从项目根目录构建。开发工具链跟踪最新稳定版，`Cargo.toml` 的 `rust-version` 只表示最低支持版本。

```bash
sudo apt install build-essential bluez systemd util-linux mount ntfs-3g
rustup update stable
cargo build --locked --release
sudo install -o root -g root -m 0755 target/release/bt-bond-sync /usr/local/bin/bt-bond-sync
bt-bond-sync --help
```

也可以从项目目录直接运行 `./target/release/bt-bond-sync`。临时挂载、提交和恢复写入需要相应的 root 权限。

### 本地 Debian 包

运行需要 BlueZ、systemd 和 util-linux（提供 `lsblk`）。建议安装 `mount` 和 `ntfs-3g`，以支持分区探测和临时只读挂载。仅用 SYSTEM 副本时不需要挂载。

在已安装 Docker、可用普通用户运行容器的 Ubuntu 上，从 Git 提交构建。先按[打包手册](docs/packaging.md)准备环境。下面以 Ubuntu 26.04 amd64 为例，安装时请只选择与系统和架构匹配的一个包。项目尚未提供公开 PPA。

```bash
./scripts/package check --suite resolute --arch amd64
ls dist/resolute/amd64/*/binary/*.deb
read -r -p '要安装或升级的 .deb 路径（以 ./ 或 / 开头） ' deb
sudo apt install "$deb"
type -a bt-bond-sync
/usr/bin/bt-bond-sync --version
```

升级时用相同的安装命令选择更高版本。手动安装的 `/usr/local/bin/bt-bond-sync` 可能在 PATH 中优先，APT 不会移除它。卸载用 `sudo apt remove bt-bond-sync`。普通卸载和 `sudo apt purge bt-bond-sync` 都保留运行时生成的敏感备份。先完成必要的恢复，确认不再需要回滚后，再由管理员按本机数据销毁策略清理事务目录和额外副本。

## 导入一个设备

先在 Windows 中配对设备并确认可用，再完整关机，避免快速启动或休眠。进入 Ubuntu 后，打开「设置 → 蓝牙」，确认两边使用同一块适配器。写入时蓝牙服务可能短暂中断，导入键鼠前请备好有线键鼠或笔记本自带的输入设备。

**1. 找到 Windows 系统分区。**

```bash
sudo bt-bond-sync partitions
```

优先选择标有「已找到 Windows」的分区。如果只看到「NTFS 候选」，请按卷标和容量核对，避开恢复分区。以下使用 `nvme0n1p3` 举例，请换成自己的分区名。

**2. 查看 Windows 已配对的设备。**

```bash
sudo bt-bond-sync devices <Windows分区名>
```

记下设备名称左侧的编号。同名设备可以按地址区分。编号由当前清单生成，Windows 配对记录有变动后请重新查询。这里也可以传入 `/dev/nvme0n1p3`、已有的只读挂载点，或带路径的 SYSTEM 注册表文件副本。对尚未挂载的分区，工具会临时只读挂载并清理本次挂载。

**3. 预览后确认导入。**

```bash
sudo bt-bond-sync add nvme0n1p3 1 --dry-run
sudo bt-bond-sync add nvme0n1p3 1
```

把 `1` 换成实际编号。预览不会写入 Ubuntu 配对或发起连接。正式导入时，核对设备和兼容性提示，输入 `y` 确认，直接回车即可取消。工具会备份有变动的 BlueZ 记录，再尝试连接。需要允许自己信任的设备主动连接时，可显式加 `--trust`。

如果提示「已识别配对，当前未连接」，请唤醒设备，切到原来在 Windows 使用的通道，再从 Ubuntu 蓝牙设置中点「连接」。此时请保留配对，避免让设备进入配对模式。连接成功后，可以在两个系统间各切换一次，验证设备能否重连。

## 常见问题

| 现象 | 处理 |
| --- | --- |
| 分区已可写挂载，或提示 Windows 休眠 | 关闭正在使用该卷的程序并安全卸载，必要时回 Windows 完整关机，再试一次。避免强制挂载或清除休眠文件。 |
| Windows 分区启用了 BitLocker | 先自行解锁，再提供只读挂载点或一致的 SYSTEM 副本。 |
| Ubuntu 找不到对应适配器 | 打开 Ubuntu 蓝牙，用 `bluetoothctl list` 核对适配器，确认它与 Windows 配对时使用的是同一块。 |
| 预览提示需要兼容设置 | 对照设备实际的配对方式。例如经典蓝牙曾要求输入 PIN 或核对数字，就应取消无 PIN 的兼容导入。需要显式核对元数据时，使用[严格模式](#严格模式)。 |
| BLE 设备提示缺失身份或记录冲突 | 先用下面的命令检查，保留两边原有记录。重新配对可能更换密钥，影响核验。 |
| 配对已保存，但未确认 BlueZ 加载 | 在 Ubuntu 设置中检查蓝牙开关，并用 `systemctl status bluetooth.service` 检查服务。如果提交报告服务恢复失败，请按[事务恢复](#回滚与事务恢复)处理。 |

```bash
sudo bt-bond-sync inspect --partition /dev/nvme0n1p3 --mount
```

`inspect` 会显示 ControlSet、适配器、设备地址和身份核验结果。BLE 记录缺少 `Address` 或 `AddressType` 时，工具会尝试用能关联到同一适配器和设备的 Windows PnP 数据核验。只缺其中一项时，也可根据同一适配器下的现有 BlueZ 配对及密钥匹配结果核验。两项都缺时，自动补全需要有效的 PnP 证据。证据不足或冲突会阻止导入。反馈问题时可提供目标设备的脱敏清单行和报错，请勿附上 SYSTEM、BlueZ `info` 文件或配对密钥。

## 严格模式

用 `plan` 逐项预览，用 `apply --commit` 提交。默认更新已有的 BlueZ 配对。以下 Bash 示例从已有的只读 Windows 挂载点读取数据，适配器和设备身份地址可从 `inspect` 的输出获取。

```bash
read -r -p 'Windows 只读挂载点 ' windows_root
read -r -p '适配器 MAC ' adapter
read -r -p '设备身份 MAC ' peer
args=(--windows-root "$windows_root" --adapter "$adapter" --device "$peer")
sudo bt-bond-sync plan "${args[@]}"
# 核对预览结果后提交
sudo bt-bond-sync apply --commit "${args[@]}"
```

- **来源**可选 `--windows-root DIR`、`--partition DEV` 或 `--hive FILE`。严格预览使用现有只读挂载或一致的 SYSTEM 副本。`inspect` 和 `apply --commit` 可使用 `--partition DEV --mount` 临时只读挂载。
- **选择设备**可重复传入 `--device MAC`，也可用 `--all` 按适配器匹配批量导入。用 `--transport classic` 或 `--transport le` 限定传输类型。`--create` 要求明确指定一个适配器和一个设备，并提供完整元数据。
- **提供证据**可用 `--config FILE` 加载 TOML。按 `[[device]]` 条目填写 `adapter`、`peer` 和已核实的字段。比如经典蓝牙换钥时，可在确认两侧类型和 PIN 长度相同后设置 `reuse_classic_metadata = true`，并用 `evidence` 记录依据。手工补充 BLE 身份时需成对填写 `windows_le_subkey` 和 `identity_type`，并说明证据。提权运行时请将配置放在 root 持有且普通用户不可写的位置，例如权限为 `0600` 的 `/etc/bt-bond-sync.toml`。
- **提交**会重新读取并检查整批配对，任何一项被拒绝都会阻止这次提交。无变动时不备份、不停服务。

## 回滚与事务恢复

写入后请记下输出中的事务编号。备份位于 `/var/lib/bt-bond-sync/transactions/`，**其中包含明文配对密钥**，请保留原有权限并避免分享。

```bash
read -r -p '事务编号 ' txn
sudo bt-bond-sync rollback "$txn"
# 核对预览结果后执行
sudo bt-bond-sync rollback "$txn" --commit
```

如果写入中断或服务恢复失败，请保留事务目录，用 `sudo bt-bond-sync recover "$txn"` 预览恢复，再加 `--commit` 执行。`recover` 处理未完成的写入或服务恢复，`rollback` 撤销已提交的配对变更。重新配对或签名计数更新后，回滚可能因当前记录与事务后态不一致而被拒绝。

## 测试与许可

自动化测试使用[合成 SYSTEM 样本](tests/fixtures/README.md)和隔离的 BlueZ 存储，覆盖配对解析、导入预览、事务和回滚。测试需要 Python 3 和 GLib 2 运行库。

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

项目采用 [MIT 许可](LICENSE)。
