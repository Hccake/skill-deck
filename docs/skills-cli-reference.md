# `skills` CLI 参考与兼容

## Skill Deck 与 `skills` CLI 的关系

[`skills` CLI](https://github.com/vercel-labs/skills) 是由 `vercel-labs/skills` 独立维护的第三方 Skill 管理工具。Skill Deck 不调用该 CLI，也不依赖 Node.js 运行；来源获取、Agent 解析、文件写入和用户工作流都由 Skill Deck 自行实现。

Skill Deck 和 `skills` CLI 会读写通用目录、Agent 专用目录中的 Skill，以及 lock 文件中共同使用的来源和版本字段。Skill Deck 根据实际位置和归属继续维护直接安装，包括 CLI 只写入专用目录的安装。

兼容范围不包括完整的 lock 内容、交互流程和执行结果。CLI 重新生成某个 Skill 的记录时，Skill Deck 的扩展字段可能丢失；两个工具对安装失败也有各自的处理方式，具体差异见后文。

Skill Deck 按兼容范围选定 `skills` CLI 的参考版本，以此确认两个工具共同使用的数据，并了解 Agent 生态的变化。第三方 CLI 的新功能只说明可能出现了新的用户需求，不会自动成为 Skill Deck 的产品需求；确定需要支持后，再根据桌面应用的使用方式重新设计。

## 兼容参考版本

| 兼容参考 | 固定值 |
|---|---|
| 参考仓库 | `vercel-labs/skills` |
| npm 包版本 | `1.13.1` |
| Git 标签 | [`v1.13.1`](https://github.com/vercel-labs/skills/releases/tag/v1.13.1) |
| Git 提交 | `d39719a60cc463f507bec94c362b15b2bdd08a4e` |
| 开发测试依赖 | `skills: 1.13.1` |

仓库固定 CLI 开发依赖的版本，使用真实 CLI 验证通用目录、专用目录和 Eve 安装。互操作测试还覆盖了 Skill Deck 读取、更新、移除已有安装后，CLI 再次安装的流程。桌面应用不会加载该依赖。CLI 1.5.23 生成的安装目录和项目 v1 记录保存为固定历史样例，用于验证旧数据的读取、转换和维护。样例注明生成版本和方法。验证入口见[测试与验证规范](./testing.md#第三方-cli-安装兼容)。

Agent 的读取位置和检测方式还需要以对应 Agent 的官方资料和实际行为为准，第三方 CLI 的配置不能单独作为 Agent 支持依据。

## 兼容范围

| 内容 | 两个工具共同使用的部分 | Skill Deck 独立实现的能力 |
|---|---|---|
| Skill 目录 | 通用目录、Agent 专用目录和目录型 Skill 内容 | 实际位置与库归属识别、内容快照、风险检查、恢复数据以及 Windows 与 WSL 之间的写入 |
| 来源 | 简写、Git URL、本地路径、Well-known 地址、分支或标签（`ref`）和 Skill 子路径的兼容含义 | 获取进度、信任信息、缓存和界面反馈 |
| Agent | 当前参考版本已知的 Agent ID，以及写入 lock 的兼容选择信息 | 用户添加的 Agent 信息、检测结果、关联关系和安装选项 |
| 全局 lock | 全局格式版本 1、2、3 的读取及当前版本 3 的共同字段 | 修改 lock 时无损保留未涉及的内容 |
| 项目 lock | 项目格式版本 1、2 的字段、排序、内容哈希和 Eve 安装位置 | 按来源补充定位信息、`remoteHash`、`pluginName` 和旧路径迁移 |
| 安装与更新 | 来源、Skill 子路径、已有安装和兼容 lock 记录 | 实际目标规划、预览、批量执行、取消、恢复和具体错误反馈 |

Skill Deck 的运行状态、预览信息、内容快照、恢复记录和用户添加的 Agent 信息不写入第三方 CLI 的数据格式。Skill Deck 只对两个工具都会读写的数据提供兼容保证。

## 通用 Skill 目录

[Agent Skills 格式规范](https://agentskills.io/specification)定义 `SKILL.md` 及 Skill 目录内部的组织方式。[Agent Skills 客户端接入指南](https://agentskills.io/client-implementation/adding-skills-support#where-to-scan)说明了生态中广泛采用的 `.agents/skills` 目录约定。Skill Deck 与 `skills` CLI 都识别以下位置：

| Skill 类型 | 目录 |
|---|---|
| 全局 Skill | `~/.agents/skills` |
| 项目 Skill | `.agents/skills` |

这些位置统称为通用 Skill 目录。具体 Agent 是否读取通用目录、是否还需要写入 Agent 专用 Skill 目录，由[Agent 模型](./agent-model.md)说明。用户目录、项目目录以及 Windows/WSL 位置切换后的路径解析规则见[Environment、Skill 位置与项目管理](./environments-and-projects.md)。

新建 Skill 目录时，命名规则遵循[参考版本的目录命名算法](https://github.com/vercel-labs/skills/blob/v1.13.1/src/skills/sanitize.ts#L128-L173)。名称转为小写并按 Unicode NFC 规范化后，含 ASCII 字母或数字的名称沿用原有的 ASCII 拼写规则。其他名称优先保留多语言文字，按完整字素截取到最多 255 个 UTF-8 字节。没有可用文字时保留可用的 ASCII 拼写，仍为空时使用 `unnamed-skill`。Skill Deck 仍会校验原始名称和目标平台的路径限制。Eve 子 Agent 的目录和标识沿用原有规则。

## 全局 lock

`skills` CLI 的全局 lock 使用以下路径，Skill Deck 读写相同位置：

- 设置 `XDG_STATE_HOME` 时使用 `$XDG_STATE_HOME/skills/.skill-lock.json`；
- 否则使用 `~/.agents/.skill-lock.json`。

全局记录读取后在内存中统一为 v3。旧 v1/v2 中的来源、时间、安装方式和未知字段保留；缺失或非字符串的 `skillFolderHash` 转为空字符串，旧 `contentHash` 移除且不用于版本比较。列表、更新检查、维护规划和最近 Agent 选择使用同一规则。浏览不改写文件，明确修改记录时才保存 v3；损坏及未来格式会阻止写入。

列表展示保留损坏记录中仍能识别的来源信息。无法解释整份记录时，实际存在的 Skill 仍可浏览，来源状态标为不完整；读取异常不会被当作空记录提交。

根对象中的 `version` 为 `3`，`skills` 按 Skill 名称保存记录。记录字段按来源类型和可用信息保存：

| 字段 | 定义来源 | 含义 |
|---|---|---|
| `source` | `skills` CLI | 规范化后的来源标识 |
| `sourceType` | `skills` CLI | GitHub、GitLab、Git、Local 或 Well-known 等来源类型 |
| `sourceUrl` | `skills` CLI | Git 等来源需要保留时记录原始来源 URL；Well-known 来源记录具体 Skill 的制品地址 |
| `sourceBaseUrl` | `skills` CLI v1.5.22 Well-known 字段 | 用于定位 Well-known 索引的输入地址 |
| `wellKnownDigest` | `skills` CLI v1.5.22 Well-known 字段 | 索引提供或根据旧版内容计算的 Skill 版本摘要 |
| `ref` | `skills` CLI | Git 引用值；Skill Deck 也可保存完整提交 SHA |
| `refKind` | Skill Deck | 可选的分支、标签或固定提交类型；旧记录缺失时按未分类引用解析 |
| `skillPath` | `skills` CLI | 来源中定位 Skill 的相对路径，可以指向目录或以 `SKILL.md` 结尾，保留目录部分的实际大小写 |
| `skillFolderHash` | `skills` CLI | 用于跟踪来源版本的哈希 |
| `commit` | `skills` CLI | 安装内容对应的 Git 提交 |
| `skillName` | `skills` CLI | 使用别名安装时，记录来源中的原名 |
| `installedAt` | `skills` CLI | 首次安装时间 |
| `updatedAt` | `skills` CLI | 最近更新时间 |
| `pluginName` | `skills` CLI | 能够识别时记录的来源插件名称 |

根字段 `lastSelectedAgents` 记录 CLI 最近一次选择的 Agent ID。Skill Deck 只将当前参考版本能够识别的内置 Agent 写入该字段，记录的是最近确认的安装选择，不表示安装已经成功。写入时机、初始选择和失败处理规则见[Agent 模型](./agent-model.md#安装初始选择与最近选择)。

CLI 还会用全局根字段 `lastSelectedScope` 记录最近选择的安装范围（`global` 或 `project`）。Skill Deck 以用户在应用中选择的位置为准，写入最近选择时保留该字段。

旧版 Skill Deck 的根字段 `defaultTargetAgents` 不再参与当前业务，重写全局 lock 时原样保留。旧全局格式转换为项目 lock 时，该字段与其他全局根字段一起移除，不进入项目格式。

## 项目 lock 与 Eve 安装位置

项目 lock 位于 `<project>/skills-lock.json`，`skills` 按安装名称保存记录。Skill Deck 可以读取 v1 和 v2。用户确认且实际需要修改安装记录时，整份文件保存为 v2。浏览、检查、预览及复制来源读取保持原文件不变。损坏或不支持的未来格式会阻止维护。

浏览 v1 项目时，列表直接读取来源和安装位置。检查更新或准备维护操作时，应用按实际目录验证原内容摘要，匹配后对同一份稳定内容计算新摘要。若旧记录使用目录名作为键，普通副本声明的原名应当唯一，并与该目录名对应。普通独立安装优先于 Eve 派生内容，多个普通副本必须一致。仅由库提供内容、文件缺失、本地内容不同、旧摘要无效或单项文件无法读取时，保留来源记录并将该项摘要留空，其他条目继续处理。单项读取失败不表示安装缺失，库文件及库私有记录保持原样。lock 本身无法读取、Environment 整体不可用或操作取消时，结束本次操作。

首次保存会把根版本与全部剩余条目的摘要一起转换，保留来源和未知字段。提交前核对整份原 lock；已完成稳定取样后，其他未操作目录的后续编辑不影响本次转换结果。

该文件通常会提交到项目仓库。记录字段按来源类型和可用信息保存：

| 字段 | 定义来源 | 含义 |
|---|---|---|
| `source` | `skills` CLI | 规范化后的来源标识 |
| `ref` | `skills` CLI | Git 引用值；Skill Deck 也可保存完整提交 SHA |
| `refKind` | Skill Deck | 可选的分支、标签或固定提交类型；旧记录缺失时按未分类引用解析 |
| `sourceType` | `skills` CLI | 来源类型 |
| `skillPath` | `skills` CLI | 来源中定位 Skill 的相对路径，可以指向目录或以 `SKILL.md` 结尾 |
| `computedHash` | `skills` CLI | 按项目根版本选择算法计算的 Skill 内容哈希 |
| `computedHashScope` | `skills` CLI | 从仓库根目录的单文件链接安装时，`skill-file` 表示只计算该文件的摘要。省略时按目录计算 |
| `subagents` | `skills` CLI | Eve 根 Agent 或具名子 Agent 的安装位置 |
| `sourceUrl` | `skills` CLI 的 Git、GitLab 和 Well-known 字段；Skill Deck 也为 GitHub 保存 | Git 来源保留获取内容所需的完整地址；Well-known 来源使用能够重新定位索引的输入地址（CLI 自 v1.5.22 支持） |
| `wellKnownDigest` | `skills` CLI v1.5.22 Well-known 字段 | 索引提供或根据旧版内容计算的 Skill 版本摘要 |
| `remoteHash` | Skill Deck 扩展 | 来源能够提供的远端版本标识 |
| `pluginName` | Skill Deck 扩展 | 用于界面展示的来源插件信息 |
| `version` | `skills` CLI 依赖同步字段 | 同步时记录的 npm 包版本，由依赖同步工具维护 |
| `via` | `skills` CLI 依赖声明字段 | 声明 Skill 的包名，`.` 表示当前项目 |
| `commit` | `skills` CLI 安装字段 | 安装内容对应的 Git 提交。CLI 按此提交恢复安装，更新时仍可跟随分支 |
| `skillName` | `skills` CLI 别名字段 | 安装名与来源原名不同时，保存来源中的原名 |

Skill Deck 可识别外部工具写入的 `sourceType: "node_modules"` 项目记录。这类 Skill 的内容由项目依赖提供，应用展示记录信息，并按实际目录提供复制、管理 Agent 和移除。包版本升级由包管理器负责，安装关联或副本由原同步工具维护。带有 `via` 声明字段的 Git 来源按原 Git 来源检查，能否更新还取决于安装记录的维护范围。

固定提交的持续获取由 Skill Deck 的 `refKind: "commit"` 和完整 `ref` 共同确定。CLI 安装提交字段 `commit` 与固定引用的用途不同；外部工具改写记录并移除 `refKind` 后，Skill Deck 将按未分类引用重新解析。读取和检查不会自动补写引用类型，来源类型随实际安装或更新一同提交。

Eve 项目可以把 Skill 安装到根 Agent 或具名子 Agent。当前参考版本使用 `subagents` 记录这些位置：

- 只安装到根 Agent 时可以省略 `subagents`；
- 同时安装到多个位置时使用字符串数组，空字符串表示根 Agent，其他值表示子 Agent 目录名；
- 普通项目不写 Eve 安装位置，也不解释现有的 `subagents`；
- 已确认属于 Eve 的旧记录缺少 `subagents` 时按根 Agent 读取，下次由 Skill Deck 修改该记录时再根据用户选择更新；
- 外部已有的 `subagents: []` 原样保留，在已确认的 Eve 项目中按照当前参考版本的规则读取；字段类型错误或数组中出现非字符串值时，按 lock 损坏处理。

Eve 的用户选择和目标模型见[Agent 模型](./agent-model.md#eve-专用安装目标)。

现有位置的兼容读取与缺失位置恢复分别授权。项目 lock 中的明确记录是恢复缺失 Eve Skill 目录的前提：缺省或空数组不授权创建此前未明确记录的根目标，记录与位置发生歧义时停止维护。恢复动作本身由更新流程定义，见[Skill 生命周期](./skill-lifecycle.md#更新)。

历史 CLI 安装可能包含缺少 `name` 的 Eve 目录或单文件；当前参考版本的目录安装保留名称。Skill Deck 结合项目记录识别这些内容，写入只支持目录型安装；必要目标包含单文件时保留文件并阻断整份 Skill，具体规则见[Skill 生命周期](./skill-lifecycle.md#更新)。

`computedHash` 的算法由项目根版本确定，Native 与 Worker 共用实现：

| 项目格式 | 内容摘要规则 |
|---|---|
| v1 | 按固定 en-US 区域排序组合相对路径和原始文件字节，排除 `.git`、`node_modules` 目录；来源中的 `metadata.json` 和 Python 缓存文件可以参与摘要 |
| v2 | 按 UTF-8 路径字节排序，明确区分路径、内容长度和文件内容；文本中的 CRLF 统一为 LF，含 NUL 的二进制文件保持原字节；包含 `node_modules`，排除 `.git`、`__pycache__`、`__pypackages__` 目录及 `metadata.json` |

两种算法均使用 SHA-256 和 `/` 路径分隔符。v1 摘要保留历史来源文件集合；v2 摘要从固定的安装内容生成。复制到另一项目时，按实际复制内容生成新摘要，来源项目不因复制而改写记录。库成员继续使用原有 v1 内容摘要规则。

安装、更新和复制成功提交时保存最终内容的新摘要。旧格式验证失败时留下空摘要；外部编辑内容不会被登记为原安装版本。

固定向量与互操作范围见[测试与验证规范](./testing.md#项目格式与内容摘要兼容)。旧 CLI 的文件排序受运行时区域设置影响，无法核实的历史摘要按上述规则留空。来源仍有效时，用户可以通过现有的重新获取和预览流程维护内容。

项目 lock 中的 Local 来源尽可能保存相对于项目根目录的路径，并统一使用 `/` 分隔符。读取时根据当前项目根目录解析，因此项目整体移动后仍可定位同一相对来源；Windows 来源与项目不在同一盘符或来源使用 UNC 地址时保留绝对路径。

Skill Deck 仍可读取旧的 `<project>/.agents/.skill-lock.json`，校验其全局格式版本后，在下次修改该项目 lock 时保存为当前路径的项目 v2。旧路径只属于 Skill Deck 的读取兼容，第三方 CLI 使用 `<project>/skills-lock.json`。

## 版本字段的用途

| 字段 | 保存的信息 |
|---|---|
| 全局 `skillFolderHash` | 保存来源版本；GitHub 记录可能使用 Git 目录树对象 ID（tree object ID）或有效内容摘要，其他 Git 和直接下载使用内容摘要 |
| 项目 `computedHash` | 按项目格式保存的内容摘要，用于 Git 和直接下载的内容比较 |
| Skill Deck `remoteHash` | 保存来源能够提供的远端版本标识；GitHub 来源使用 Skill 目录的目录树对象 ID |
| `wellKnownDigest` | 保存 Well-known 索引提供或根据旧版内容计算的版本摘要 |

用于比较的版本信息按来源类型选择：

- GitHub 有有效目录树对象 ID 时保留 tree 比较；项目只有有效 `computedHash` 或全局保存内容摘要时，获取完整内容进行比较。
- GitLab 和普通 Git 使用全局 `skillFolderHash`。项目中使用有效的 `computedHash`；该字段为空时无法判断更新，来源有效时可以重新获取内容。历史 `remoteHash` 不代替当前内容摘要。
- 直接下载使用全局 `skillFolderHash` 或项目 `computedHash` 中的有效 SHA-256 来源摘要，只有明确的可维护 URL 和成员路径才允许获取。
- Well-known 使用 `wellKnownDigest`，其他哈希字段不能替代该摘要。

全局内容摘要没有声明算法，同一来源快照会提供 v1、v2 两种候选：匹配任一种表示没有更新，两者均不匹配表示有更新。检查只保存比较结果。成功安装或更新使用内容摘要的来源后，全局记录写入新算法摘要；GitHub 目录树值与 Well-known 协议摘要分别保留原有语义。

项目 v2 记录中的内容摘要若仅匹配 v1 摘要，表示记录与声明格式不一致。应用保留原记录，提示无法可靠比较；来源有效时可通过已有的重新获取和预览流程处理。

这些字段的含义和比较方式保持独立。远端版本的获取与缺少版本信息时的行为见[更新检查](./update-checking.md)。

## 修改 lock 文件后的数据保留情况

### Skill Deck 修改 lock 文件

新版 CLI 的 `installMode: "copy"` 是整份 Skill 的粗粒度安装偏好。Skill Deck 仍按各实际位置维护链接和副本：同来源内容更新与路径迁移原样保留该字段，新安装、复制和实际 Agent 关联变化则按目标计划写入或清除。普通 Agent 专用位置均为副本时记录 `copy`，含链接或混合形态时省略；通用内容目录、Eve 强制副本和库位置不用于判断。单个字段无法完整表达混合形态，其他工具后续重新安装仍遵循自身规则。

Skill Deck 修改全局或当前格式的项目 lock 时，只替换本次操作负责的根字段或 Skill 记录。旧项目首次保存还会整份转换版本和摘要。保存结果会保留：

- 其他 Skill 记录；
- Skill 记录中的未知字段；
- 根对象中的未知字段；
- 其他进程在本次操作期间写入、且不与本次修改冲突的内容。

普通 Git 目录安装在取得完整提交号后，将 `commit` 与内容摘要一起写入全局或项目 lock。重装和更新已有记录时，应用核对来源和本次取得的提交。缺少提交号的旧记录可在下次安装或更新时补齐。来源变化、原提交无效或本次提交无法核实时，已有提交记录和内容都保留。仅调整关联、取消操作或检查更新时也保留原提交。

更新保留 Git 来源的有效 `via` 声明。用户确认独立重装后，该安装解除与声明方的关系。跨项目复制仅在复制内容的摘要与来源记录一致时沿用 Git 提交号。

只要记录中存在 `computedHashScope` 字段，就视为显式声明了摘要范围，值为 `null` 或未知类型时也一样。带有这项声明或外部别名的记录保留原字段，允许调整 Agent 关联和移除。应用暂停这些记录的版本比较、内容替换及保留来源的复制，避免把单文件摘要与整个目录比较。应用按实际 lock 键识别这些记录，未涉及的字段继续保留。旧记录的 `skillName` 与旧键完全相同时，该字段只重复了原键。确认目录归属并迁移到 Skill 原名时，应用会省略这个冗余字段，避免下次更新时误判为别名。

如果其他进程修改了本次操作负责的同一字段、Skill 记录或项目根格式版本，Skill Deck 会报告冲突。首次转换时，整份原文档的变化都会使待提交结果失效。同一批更新由第一个成功写入的 Skill 完成转换，后续各项按转换后的记录核对外部变更。写入项目 v2 时，lock 末级目标必须为普通文件。多个进程同时修改 lock 文件时的完整处理规则见[执行与恢复](./execution-and-recovery.md#原子写入与-lock-提交)。

来源类型发生变化时，Skill Deck 会清除原来源已经失效的已知字段，并继续保留未知字段。Skill 原始名称是新记录的 lock 键，安全化后的名称只用于磁盘目录；读取旧记录时，应用先精确匹配原始名称，再兼容与安装目录同名的旧安全化键。其他安全化后相同的名称不会被猜测为当前 Skill。后续正常安装、更新、复制、移除或管理 Agent 的事务会完成必要的键迁移，不提供独立迁移页面。

### 使用 `skills` CLI 修改 lock 文件

当前参考版本的 CLI 在安装或重新安装某个 Skill 时，按自身支持的字段替换该 Skill 的记录。该记录中的 `remoteHash`、项目 `pluginName` 等扩展字段可能丢失；`sourceUrl` 是否写入取决于来源类型，Git、GitLab 和 Well-known 项目记录会保存该字段，GitHub 项目记录通常省略。

CLI 改写全局 lock 时保留根对象中的其他字段和未涉及的 Skill 记录。改写项目 lock 时，根对象只输出 `version` 和 `skills`，未涉及的 Skill 记录继续保留。Skill Deck 读取改写后的兼容字段；依赖缺失字段的功能按实际可用信息处理，不推测丢失的值。

## 来源解析与发现

为了让两个工具能够理解相同的来源和安装记录，Skill Deck 保持以下兼容行为：

- 在解析 Git URL 时先提取 `#ref`，并按相同顺序处理 Skill 筛选条件和 `ref`；
- SSH 和私有 Git 输入保留认证所需的原始写法；
- 自建 GitLab 的 tree 页面保留实际协议、端口和多级仓库路径；GitHub、GitLab 的镜像地址保留镜像主机和完整代理前缀，作为普通 Git 来源获取；
- 来源页面中的引用和子路径按 URL 语义解码一次，页面查询参数不进入子路径；在 URL 归一化前和子路径解码后检查路径安全；
- 带页面路径的 Well-known 地址只读取对应范围内的索引；
- 内部 Skill 的标记 `metadata.internal` 接受布尔值 `true`、字符串 `"true"` 和 `"1"`；明确指定名称时可以选择内部 Skill，通配选择仍只包含公开 Skill。已安装内容正常显示；
- `skillPath` 保留来源中的目录大小写；目录路径和以 `SKILL.md` 结尾的文件路径都解析到对应 Skill 目录，根目录的 `SKILL.md` 对应来源根目录；
- 查找范围包括来源根目录、优先目录、插件清单和递归目录。CLI 将 Agent 当前和历史使用的项目目录按路径排序。Skill Deck 保留原有的查找顺序和兼容目录。同名 Skill 出现在多个目录时，两个工具可能优先找到不同的副本。
- 项目 lock 筛选、找到 Skill 后跳过其子目录的规则、同名去重和结果排序，在应用所在系统与 WSL 中保持一致；
- Well-known 地址、旧版索引、制品摘要和归档路径遵循当前参考版本的兼容规则；
- 安装内容保留隐藏文件，并按兼容规则排除版本控制、缓存和工具生成的数据。

Skill Deck 可以自行增加获取缓存、进度、信任信息和安全检查，只要最终识别的 Skill、相对路径和兼容 lock 数据保持相同含义。

## 参考 CLI 中的 Agent 信息和新功能

`skills` CLI 的 Agent 注册表可以帮助发现新的 Agent、读取位置和适配方式。Skill Deck 更新随应用提供的 Agent 信息前，还要核对对应 Agent 的官方资料和实际行为，再把确认后的内容纳入自身注册表。

[CLI 的 Agent 名录](https://github.com/vercel-labs/skills/blob/v1.13.1/src/agents/definitions.ts)将 MiniMax Code 和 Augment 的项目及全局安装位置设为通用目录。Skill Deck 识别这两个 Agent 对通用目录的读取能力，也保留原有专用目录的关联与维护入口。目录规则和依据见[Agent 模型](./agent-model.md#已有-agent-的通用目录与兼容目录)。

Skill Deck 写入 CLI 的最近选择字段 `lastSelectedAgents` 时，只保存当前参考版本能够识别的内置 Agent ID。CLI 已移除 `iflow-cli`，Skill Deck 继续识别 iFlow 的专用目录，但不再把该 ID 写入最近选择。用户添加的 Agent 定义保存在应用配置中。库应用选择保存在对应 Environment 的库应用记录中。

检测结果、关联关系、安装位置分组和界面筛选由 Skill Deck 自行计算，完整规则见[Agent 模型](./agent-model.md)。

第三方 CLI 推出新功能后，先确认它解决的用户问题、适用人群以及是否与 Skill Deck 的使用场景相同。确定需要支持后，再结合桌面应用如何展示状态、批量处理、请求确认、报告错误，以及如何支持取消、恢复和无障碍操作，重新设计具体方案。

## 两个工具在安装和更新时的差异

两个工具都会根据保存的来源重新取得完整 Skill。CLI 更新重新调用安装流程，重放已记录的 Eve 目标，其 Agent 选择仍遵循 CLI 安装规则。Skill Deck 对可维护的记录按整份 Skill 发起更新，从实际安装确定既有目标；通用目录不是更新前提，新检测到的 Agent 也不会自动加入本次更新。

CLI 默认只递归获取与主仓库位于同一主机的 Git 子模块。[获取子模块前](https://github.com/vercel-labs/skills/blob/v1.13.1/src/sources/git.ts#L672-L775)，CLI 会核对配置中的名称和路径，确认当前提交中存在对应的子模块记录，并跳过 UTF-8 编码无效或对应关系不明确的条目。获取失败时，CLI 会提示用户。

Skill Deck 不自动下载子模块。Native 和 WSL 都允许先扫描目录和读取候选元数据，准备内容时再按选中的 Skill 目录判断未初始化的子模块是否影响内容。同仓库中的其他独立 Skill 仍可安装和更新。无法解析子模块状态或提交不一致时，应用暂停准备该来源。用户可以先在本地取得完整仓库，再从本地目录导入。仅查询提交的流程不受影响。

Skill Deck 在预览中列出实际位置、保留有差异副本的选择，以及已有项目记录明确允许恢复的 Eve 目录。预览、批量执行、取消、恢复和错误反馈属于 Skill Deck 自身的工作流。比较版本时按上述内容摘要和来源版本规则判断；旧项目无法验证的摘要保留为空。

项目 v1 通过历史固定样例回归，当前互操作按[兼容参考版本](#兼容参考版本)验证。旧 CLI 继续写入 v2 文件时可能生成与声明格式不符的摘要，应用会按实际比较结果处理。

第三方 CLI 可以从本地路径安装，并在项目 lock 中保存 `sourceType: "local"`；这类记录没有远端更新能力。Skill Deck 在复制本地来源 Skill 时保持相同含义。没有有效来源记录的 Skill 只复制实际内容，不伪造来源类型；具体规则见[Skill 生命周期](./skill-lifecycle.md#复制到项目)。

CLI 可写入符号链接指向的 lock。Skill Deck 的项目和全局 lock 写入要求末级路径为普通可写文件，或尚不存在；遇到链接、目录联接或只读文件时停止写入，保留原文件与链接目标。父目录沿用所属 Environment 的路径解析规则。

两个工具对符号链接失败的处理不同。当前参考版本的 CLI 会自动改用复制，但仍在结果中保留原始链接模式，并标记 `symlinkFailed: true`。Skill Deck 会终止本次操作，用户重新预览后可以改选复制。读取相关结果字段时，需要按照实际执行操作的工具进行解释。

完整安装、更新和复制流程见[Skill 生命周期](./skill-lifecycle.md)，内容安全、原子写入和恢复规则见[执行与恢复](./execution-and-recovery.md)。

## 更新参考版本

1. 核对 npm 包版本、Git 标签、提交和本地参考仓库的状态，查看与上一参考版本之间的变更。
2. 同步 `package.json`、`pnpm-lock.yaml`、`pnpm-workspace.yaml` 中的精确版本例外，以及本文的版本表和源码链接。关于页从开发依赖读取版本号。
3. 仅更新参考版本时，用 `pnpm install --frozen-lockfile` 核实依赖，再运行 `node --test scripts/__tests__/skills-cli-reference.test.mjs`。涉及版本显示时补跑关于页测试。
4. 若上游改变了共享目录、来源解析、lock 格式或安装语义，先确认对 Skill Deck 的影响，再运行受影响的[兼容测试](./testing.md#第三方-cli-安装兼容)。Agent 的读取目录另行核对官方资料。修改产品代码时按[实际变更范围](./testing.md#按改动类型选择验证)验证。

第三方 CLI 的内部实现和独立功能由其维护方验证。项目保留的真实 CLI 用例应当检验两个工具能否继续处理对方创建的数据。
