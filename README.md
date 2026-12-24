# bt-bond-sync

在同一台 Windows / Ubuntu 双系统电脑上，将 **Windows 已有配对单向导入 Ubuntu BlueZ**。两端必须使用同一块蓝牙适配器。整个过程在本机离线进行。程序只读 Windows，默认预览，不会启动自动同步任务。重新配对可能使另一端的记录失效。

**先准备有线键盘、鼠标或其他可用输入。** 提交和回滚期间蓝牙会短暂断开。首次操作请逐设备核对，避免直接使用 `--all`。本项目已经做过隔离测试，真实键鼠、真实 Windows 卷和双系统切换仍**未验证**。

## 安装与权限

目标环境为带 systemd 的 Ubuntu、Linux 5.6 以上的 `openat2` 和已挂载的 `/proc`。需要 BlueZ、util-linux，临时挂载需要 ntfs-3g。测试还需要 Python 3 和 GLib 2 的运行库。使用 rustup 和项目锁定的 Rust 1.95.0，按需安装缺少的软件包。

```bash
sudo apt install build-essential bluez util-linux ntfs-3g python3
rustup toolchain install 1.95.0 --profile minimal --component rustfmt --component clippy
cargo build --locked --release
sudo install -o root -g root -m 0755 target/release/bt-bond-sync /usr/local/bin/bt-bond-sync
bt-bond-sync --help
bt-bond-sync discover
```

普通用户可执行有读取权限的清单和预览。默认 BlueZ 和事务目录通常只有 root 能读。程序不调用 sudo，不要设置 setuid。生产提交、临时挂载和恢复写入需要 root 及相应系统权限。程序仅在固定系统路径运行子进程，清除继承环境，无 shell 拼接。

## 在这台电脑上操作

1. 在 Ubuntu 中先配对目标设备并确认能够输入。记录 `bluetoothctl list` 显示的适配器地址和 `bluetoothctl devices Paired` 显示的设备身份地址。保留 Ubuntu 记录。
2. 启动 Windows，使用同一适配器配对并测试。完整关闭 Windows，再进入 Ubuntu。避免快速启动、休眠和混合关机。不要通过清除休眠文件或强制修复 NTFS 来继续。
3. 先确认分区。这里按用户提供的 **`/dev/nvme0n1p3`** 举例。已只读挂载可直接传 `--partition`，已可写挂载请停止操作。只有在确认该卷尚未挂载时才运行以下挂载步骤。

```bash
bt-bond-sync discover
dev=/dev/nvme0n1p3
mnt=$(sudo mktemp -d /run/bt-windows.XXXXXXXX)
sudo mount -t ntfs-3g -o ro,norecover,nosuid,nodev,noexec "$dev" "$mnt"
findmnt --mountpoint "$mnt" --output SOURCE,TARGET,FSTYPE,OPTIONS
sudo /usr/local/bin/bt-bond-sync inspect --partition "$dev"
```

4. 核对 `ControlSet`、适配器和设备身份。下面使用 Bash 变量，输入清单中的实际 MAC。不要输入任何密钥。BLE 以身份地址为准，不能使用轮换的子键地址。首次先不用配置预览，按拒绝理由补充有独立依据的元数据。

```bash
read -r -p '适配器 MAC ' adapter
read -r -p '设备身份 MAC ' peer
tool=/usr/local/bin/bt-bond-sync
args=(--partition "$dev" --adapter "$adapter" --device "$peer")
sudo "$tool" plan "${args[@]}"
```

需要配置时，按下节说明编辑 `/etc/bt-bond-sync.toml`，然后执行 `args+=(--config /etc/bt-bond-sync.toml)`。只需要一种传输时可执行 `args+=(--transport classic)` 或 `args+=(--transport le)`。不指定时处理 Windows 中该设备的全部传输。

5. 再次预览。逐项核对路径、涉及的段、字段和警告。确认无拒绝且确实需要改动后，在同一个终端使用相同选择器提交。记录输出中的随机事务编号。

```bash
sudo "$tool" plan "${args[@]}"
sudo "$tool" apply --commit "${args[@]}"
systemctl is-active bluetooth.service
bluetoothctl info "$peer"
```

6. 测试键盘和鼠标。原服务若处于 inactive，工具会保留该状态。需要加载时可手动执行 `sudo systemctl start bluetooth.service`，尊重已有的屏蔽设置。只对本轮手工创建的挂载执行 `sudo umount "$mnt" && sudo rmdir "$mnt"`。不要卸载原有挂载。
7. 依次启动 Windows 和 Ubuntu，分别确认能重连并输入，期间不删除或重新配对设备。回滚请在独立试验轮次进行，避免设备使用后签名计数已变化导致回滚被拒绝。

## 来源与选择器

| 操作 | 行为 |
|---|---|
| `discover` | 列出块设备和实际挂载，不挂载分区 |
| `inspect` | 仅显示 Windows 脱敏清单，包含传输、子键地址和冲突 |
| `plan`、`apply`、`apply --dry-run` | 等价的只读预览。必须给出可重复的 `--device MAC` 或 `--all` |
| `apply --commit` | 重新读取并检查整批，任一拒绝都会阻止提交。无变化时不备份、不停服务 |
| `rollback TXN_ID`、`recover TXN_ID` | 默认只读预览。显式加 `--commit` 才执行 |

- `--windows-root DIR` 为实际只读挂载点，`--partition DEV` 为真实 NTFS 块设备，`--hive FILE` 为一致的 SYSTEM 普通文件副本。三者互斥。默认查找唯一已挂载的只读 Windows 安装，同卷按设备身份去重。可写 NTFS 上的副本也会被拒绝。BitLocker 请用已合法解锁的只读来源。
- 只想先看未挂载的分区，可运行 `sudo /usr/local/bin/bt-bond-sync inspect --partition /dev/nvme0n1p3 --mount`。仅 `inspect` 和 `apply --commit` 可与命令行显式 `--partition DEV --mount` 连用。临时挂载在私有命名空间中使用 `ro,norecover,nosuid,nodev,noexec`，解析后先清理，再进入事务。预览需要已有只读挂载或离线副本。程序不接管用户已有的挂载。
- 核验 `Windows/System32/config/SYSTEM` 的大小、主 hive 标记、校验和、序号、根节点和解析诊断。拒绝已知 dirty 或休眠状态，未知时会警告。只读挂载成功不能证明 Windows 已完整关闭。不重放日志，不恢复删除记录。按 `Select\Current` 选择，`--control-set 1..999` 可显式指定现存集。不会自动回退。
- `--adapter MAC` 限定适配器。显式设备在多个适配器命中时必须指定。MAC 接受 12 位十六进制或六组冒号形式。`--transport auto|classic|le` 默认 auto。`--all` 按同 MAC 适配器匹配，仅 Linux 存在的设备会列出并跳过。
- 默认仅更新已有 `/var/lib/bluetooth/<适配器>/<设备>/info`。可用 `--bluez-dir DIR` 选择存储根。`--create` 要求显式一个适配器、一个设备、已存在且可信的 Linux 适配器目录和完整元数据。不自动设置 Trusted，不动缓存或控制器隐私策略。
- `-v`、`-vv` 提供脱敏诊断。输出仍含设备地址和本机路径，请按隐私信息处理。正常结果在 stdout，警告和错误在 stderr。管道关闭不会触发重复提交。

## 显式配置与证据

使用 `sudoedit /etc/bt-bond-sync.toml` 建立文件，确保 root 持有并执行 `sudo chmod 0600 /etc/bt-bond-sync.toml`。提权时每级目录也必须为 root 所有且其他用户不可写。不要从可写的项目目录或 /tmp 加载提权配置。仅通过 `--config FILE` 加载严格 TOML，CLI 指定来源时覆盖整个配置来源组。配置不能授权挂载、提交、创建或回滚。

以下地址来自合成样本。**请勿照抄示例的安全参数**。只有确认了对应事实才保留相应设置，删除不适用的项。配置不需要填入配对密钥。

```toml
bluez_dir = "/var/lib/bluetooth"

[source]
partition = "/dev/nvme0n1p3"
# 也可以单独使用 windows_root 或 hive
# control_set = 2

[[device]]
adapter = "10:20:30:40:50:60"
peer = "22:33:44:55:66:88"
reuse_classic_metadata = true
evidence = "合成示例，两次 Classic 配对类型和 PIN 长度已核实相同"

[[device]]
adapter = "10:20:30:40:50:60"
peer = "D2:34:56:78:90:AB"
windows_le_subkey = "400000000004"
identity_type = "static"
irk_order = "direct"
le_role = "central"
le_auth = 1
allow_encryption_only = true
evidence = "合成示例，使用生成脚本确定身份、角色、认证和 IRK 字节序"
```

每个 `adapter`、`peer` 组合只能出现一次。手工补充身份或安全元数据时需用非空 `evidence` 说明依据，程序不会打印说明。程序只能检查证据是否存在及是否与已知信息冲突，无法证明说明真实。

- **Classic** 按原序写 LinkKey。换钥需确认复用原元数据，或同时提供核实的 `classic_type` 和 `pin_length`。新段要求后者。拒绝调试类型 3 和与已有记录不一致的元数据。
- **身份** 优先使用 Windows Address。缺失时需已有相同身份和类型，或逐设备提供 `windows_le_subkey` 和 `identity_type`。随机地址只接受合法 static 身份。相同身份的冲突 LTK 会拒绝导入，IRK-only 影子不能补全其他记录。
- **BLE** LTK 按原序。legacy 角色证据不足时需要 `le_role`，只存在 peripheral 记录时须明确 `peripheral`。SC 使用 central。缺认证时仅可沿用参数与 LTK 均相同的旧类型，或提供经核实的 `le_auth`。0/1 表示 legacy 未认证/认证，2/3 表示 SC 未认证/认证。MITM 请求和零 EDIV、ERand 均不能单独证明安全类型。拒绝降级。
- **IRK** 仅用 peer IRK。原序和逐字节逆序与旧 IRK 对比，无法唯一确认且候选不相同时需独立的 `irk_order = "direct"` 或 `"reverse"`。无 Windows IRK 时保留已有 IRK 并警告，需要解析别名却不能确认 IRK 时拒绝。
- **签名** 同一 CSRK 保留原计数与认证字段。冲突或换 LTK 时无法确认已有签名键会拒绝。Windows 独有 CSRK 时仅在明确接受 `allow_encryption_only = true` 后导入加密记录，不生成签名段。依赖签名的功能可能不可用。

## 备份、回滚与故障恢复

生产写入要求受支持的 bluetoothd 版本。目标须为 root:root 私有普通文件，支持 0600 或 0400，最大 1 MiB。拒绝符号链接、硬链接、异常权限、额外 xattr/ACL、重复或歧义 INI 字段。事务锁和备份位于 `/var/lib/bt-bond-sync/transactions/`。事务目录 0700，清单、锁和前后镜像 0600。**镜像含明文密钥**，只供 root 恢复使用，不要上传、公开、复制到共享目录或随意编辑。历史备份不自动删除。密钥缓冲尽量清零，无法保证清除解析依赖或系统内存中的全部副本。

有变化时记录原服务状态，创建可追踪的 systemd 运行时屏蔽，停服务并复核，持久化整批前后镜像和缺失标记，再逐文件同目录写入、同步、重验、rename 并同步目录。单文件替换原子，批量一致性依靠日志和逆序恢复。只解除能确认由本事务创建的屏蔽。原先 active 的服务会重新启动并验证。

```bash
read -r -p '事务编号 ' txn
sudo /usr/local/bin/bt-bond-sync rollback "$txn" --dry-run
# 确认要撤销已提交的事务后执行
sudo /usr/local/bin/bt-bond-sync rollback "$txn" --commit
```

进程中断或服务恢复失败时，保留事务目录。若没有记下编号，可以用 `sudo ls -1 /var/lib/bt-bond-sync/transactions/` 查看 32 位小写十六进制目录名。使用报错中对应的编号。

```bash
sudo /usr/local/bin/bt-bond-sync recover "$txn"
sudo /usr/local/bin/bt-bond-sync recover "$txn" --commit
```

未完成的 apply 或 rollback 恢复到前态。已经持久化提交的事务仅补做服务恢复。重复 recover 安全。显式 rollback 要求所有目标仍与后态相同，只会删除事务创建且为空的设备目录。若设备被重新配对、签名计数增长、目录被替换或备份变化，请保留现场并逐项核对报告的路径。不要强行覆盖、删除日志或手工解除不明来源的屏蔽。有未完成事务时无法开启新的写事务。

| 退出码 | 含义 |
|---|---|
| 0 | 成功、无变化、帮助、版本 |
| 2 | 参数或配置无效 |
| 3 | 来源缺失、多义、可写、锁定、布局或挂载问题 |
| 4 | SYSTEM 损坏、不一致或需恢复 |
| 5 | 无匹配、证据或格式问题、版本不支持 |
| 6 | 权限不足 |
| 7 | 互斥锁、备份或写入失败，无未解决的数据变更 |
| 8 | 服务或临时挂载清理失败，事务数据状态已知 |
| 9 | 一致性无法确认或恢复冲突，保留现场 |

## 验证范围

按 [PROMPT.md](PROMPT.md) 的数据契约支持 BlueZ **5.55、5.64、5.72、5.83、5.85、5.88**。5.55 写 SlaveLongTermKey，较新版本同时维护 PeripheralLongTermKey 和 SlaveLongTermKey。版本号识别无法验证发行版补丁。参考 [BlueZ 5.85 的持久化实现](https://github.com/bluez/bluez/blob/5.85/src/adapter.c)、[systemctl 屏蔽语义](https://man7.org/linux/man-pages/man1/systemctl.1.html) 和 [ntfs-3g 挂载选项](https://manpages.ubuntu.com/manpages/noble/en/man8/ntfs-3g.8.html)。

本机检测到 `bluetoothd --version` 为 **5.85**。设备类别只在合成数据上覆盖 Classic、BLE、双模。未使用真实配对记录。其他 Windows 驱动布局、跨版本 IRK 通用顺序、Windows 离线签名计数、真实临时挂载、系统服务停启、实机键鼠重连及实机回滚均**未验证**。详见 [验收记录](VALIDATION.md) 和 [合成样本生成说明](tests/fixtures/README.md)。

代码和合成样本采用 [MIT 许可](LICENSE)。
