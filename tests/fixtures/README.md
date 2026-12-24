# 合成 SYSTEM

这里的生成器和二进制文件 SYSTEM 均按仓库根目录的 [MIT 许可](../../LICENSE) 发布。可以独立使用或再分发，分发时请一并提供许可证。所有地址和字节均为测试数据。没有使用 Windows 文件、注册表导出、硬件配对记录或第三方 hive 模板。

在仓库根目录运行 `python3 tests/fixtures/generate.py` 即可重新生成。脚本仅使用 Python 3 标准库，按 [REGF 文件格式](https://github.com/msuhanov/regf/blob/master/Windows%20registry%20file%20format%20specification.md) 构造主基块、一个 HBIN、对齐的 NK、LI、VK、数据及 SK 单元、剩余空闲空间和 XOR 校验和。生成结果是解析测试用的完整主 hive，不是可引导的 Windows 系统。

- Select 的 Current 为 2，Default 为 1，001 含独有的诱饵设备。
- 002 含两个适配器、跨适配器同名设备、Classic 和 LE 同名值与子键、适配器本地 IRK、IRK-only 影子、映射到同一静态地址的冲突别名、单个有效 RPA 别名和缺 Address 的记录。
- Devices 树还包含中英文 Name、LEName、非法控制字符和一台未配对的扫描设备，用来验证友好名称及列表过滤。
- 字段大小写混用。EDIV 为 4660，ERand 为 72623859790382856。脚本生成固定测试向量。单元测试在内存中修改原始声明长度、类型和基块来验证拒绝路径。

CLI 测试还会用 `generate.py --identity-fixture FILE` 在临时目录单独生成一份 SYSTEM。它包含五条以 FF 开头、身份字段不全的记录，覆盖子键别名、同名设备、有无设备 IRK、Devices 候选字段的不同声明类型、Windows PnP 地址类型证据一致时自动补全，以及互相冲突的 PnP 证据仍拒绝。字段仅用于验证诊断、PnP 补全和拒绝路径，不代表真实 Windows 版本的完整存储约定。

不要用实际 SYSTEM 或真实 info 替换本目录的样本。
