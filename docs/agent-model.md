# Agent 模型

AI Agent 独立于 Skill Deck 安装和运行。Skill Deck 保存其 Skill 读取位置和检测位置，再按当前 Environment 和 Scope 解析路径与状态。内置 Agent 和自定义 Agent 使用同一个注册表及同一套读取、检测和关联规则。

```mermaid
flowchart LR
    Provided["随应用提供的信息"] --> Registry["Agent 注册表"]
    Added["用户添加的信息"] --> Registry
    Registry --> Resolve["按 Environment 及全局或项目位置解析"]
    Resolve --> Detection["检测 Agent"]
    Resolve --> Directory["检查 Skill 目录"]
    Directory --> Association
    Resolve --> Association["计算关联关系"]
    Detection --> Display["卡片、详情与筛选"]
    Association --> Display
    Resolve --> Selection["目标选择与最近选择"]
```

Skill 读取位置说明 Agent 在全局或项目中扫描哪些目录，Agent 检测位置用于推测它是否安装。检测结果、目录状态和关联关系分别计算；界面根据这些结果组织卡片、详情、筛选和安装选择。

## Agent 注册表

运行时注册表由随应用提供的信息和有效的用户添加信息合并而成。每个 Agent 使用唯一的 `AgentId`，由小写英文字母、数字和连接各段的连字符组成，例如 `claude-code`。用户可以为尚未收录的 Agent 添加 Skill 读取位置和检测位置，扩充注册表。

| 信息来源 | 维护方式 | 维护权限 | Skill 工作流 |
|---|---|---|---|
| 随应用提供 | 随应用维护；参考第三方 `skills` CLI 的变化，并以对应 Agent 的官方资料和实际行为为主要依据 | 只读 | 与用户添加的信息相同 |
| 用户添加 | 用户在本机添加和维护 | 可以添加、编辑和删除 | 与随应用提供的信息相同 |

信息来源决定维护权限。安装、更新、移除、复制、管理 Agent、检测、关联和安装初始选择都使用同一份注册表快照与同一套规则。

第三方 `skills` CLI 的 Agent 注册表用于发现可能出现的 Agent、路径和适配方式。Skill Deck 在更新随应用提供的信息前，需要核对对应 Agent 的官方资料和实际行为；确认后的 Skill 读取位置和 Agent 检测位置再按桌面端工作流纳入自身注册表。具体参考原则见[skills CLI 参考与兼容](./skills-cli-reference.md#参考-cli-中的-agent-信息和新功能)。

表单和变更会记录打开时的注册表版本。注册表发生实际变化后，用户需要重新确认；保存等价信息不会改变版本。用户添加的信息无法读取时，应用继续展示随应用提供的信息，并将加载失败的内容单独标记为不可用。

## Skill 读取位置与 Agent 检测位置

Skill Deck 为每个 Agent 保存以下跨 Environment 共享的稳定内容：

- `id` 与 `displayName`；
- Agent 在全局和具体项目中分别使用的 Skill 读取位置；
- 每种读取场景是否扫描通用 Skill 目录、Agent 专用 Skill 目录或两者；
- 一个或多个用于判断 Agent 是否安装的检测位置；
- 随应用提供的别名、旧版路径和适配信息。

通用 Skill 目录包括全局的 `~/.agents/skills` 和项目根目录下的 `.agents/skills`。Agent 专用 Skill 目录由具体 Agent 产品规定。Skill Deck 按 Agent 在两类目录中的读取规则判断关联关系。

通用目录约定与 Agent Skills 格式规范的区别，以及与第三方 CLI 共用目录时的兼容规则，见[skills CLI 参考与兼容](./skills-cli-reference.md#通用-skill-目录)。

Agent 分别声明是否支持全局和项目范围，并在支持的范围内使用以下扫描方式：

| 值 | 含义 |
|---|---|
| `Standard` | 只扫描通用 Skill 目录 |
| `Private` | 只扫描 Agent 专用 Skill 目录 |
| `Both` | 同时扫描两类目录 |

`Standard` 表示 Agent 在对应的全局或项目中扫描 `.agents/skills` 目录，不表示其中的 Skill 适用于所有 Agent 或任务。

同一个 Agent 在全局和项目范围内可以采用不同的扫描方式。界面使用相应的中文说明，并分开展示检测结果和目录检查结果。

注册表中的 Skill 读取位置和 Agent 检测位置在所有 Environment 间共享。实际路径、检测结果和目录状态在当前 Environment 中解析；切换 Environment 后，同一份声明会得到新的运行时结果。符号链接或复制属于每次 Skill 安装和维护操作，见[Skill 生命周期](./skill-lifecycle.md)。

### 自定义路径

用户添加的 Agent 信息支持以下路径声明：

- Agent 在全局读取时使用的 Skill 读取位置，可以相对于当前 Environment 的用户主目录（Home）或配置目录（ConfigHome），也可以使用绝对路径；
- Agent 在项目内读取时使用的 Skill 读取位置，以项目根目录为基准并使用相对路径；
- 检测路径可以使用 Home、ConfigHome、项目根目录或绝对路径；
- 项目相对路径只有结合当前已添加项目的记录，才能解析为绝对路径。

绝对路径按其所在的操作系统用户空间解释。与当前 Environment 不匹配的路径声明会被标记为不可用，原始配置继续保留。应用所在系统、Windows/WSL 切换、全局与项目位置和路径解析条件见[Environment、Skill 位置与项目管理](./environments-and-projects.md)。

随应用提供的信息可以包含旧版路径、别名和专用适配信息。用户添加的信息使用前述通用读取位置、路径和检测条件。

### 已有 Agent 的通用目录与兼容目录

Droid、Pi 和 Kilo Code 在全局及项目范围中都可读取通用 Skill 目录，原有专用目录继续参与维护。Codex 保留已有的通用目录支持及 CODEX_HOME 专用位置。

| Agent | 当前专用位置 | 兼容处理 |
|---|---|---|
| [Augment](https://docs.augmentcode.com/cli/skills) | 项目 `.augment/skills`，全局 `~/.augment/skills` | 同时识别通用目录和专用目录 |
| [MiniMax Code](https://github.com/MiniMax-AI/mcode-stack) | 项目 `.minimax/skills`，全局保留历史位置 `~/.minimax/skills` | 识别全局和项目通用目录，原有副本保持原位 |
| Droid | 项目 `.factory/skills`，全局 `~/.factory/skills` | 与通用目录同时读取 |
| Pi | 项目 `.pi/skills`，全局 `~/.pi/agent/skills` | 与通用目录同时读取 |
| Kilo Code | 项目 `.kilo/skills`，全局 `~/.kilo/skills` | 已存在的 `.kilocode/skills` 继续读取和维护；检测兼容 `.kilo` 与 `.kilocode` |

Antigravity IDE 与 Antigravity CLI 在项目中读取 `.agents/skills`，全局当前目录共用 `~/.gemini/config/skills`。IDE 保留 `~/.gemini/antigravity/skills`，CLI 保留 `~/.gemini/antigravity-cli/skills` 和 `~/.gemini/skills`；这些兼容目录仅在已存在时参与读取和维护。新增关联使用当前目录，当前物理位置共用时合并为一项写入。两者检测分别依据 `.gemini/antigravity` 与 `.gemini/antigravity-cli`，共享配置目录不能单独证明任一产品已安装。CLI 的兼容目录可能优先于当前目录，应用按实际位置展示并维护内容，不自动迁移。目录依据：[Antigravity Skills](https://antigravity.google/docs/skills)、[配置发现](https://antigravity.google/docs/customization-discovery)。

Reasonix 的项目目录为 `.reasonix/skills`。全局目录优先使用所属 Environment 中非空的 `REASONIX_HOME`，否则 Windows 使用 `%APPDATA%/reasonix`，APPDATA 缺失时使用 `~/AppData/Roaming/reasonix`；macOS、Linux 与 WSL 使用 `~/.reasonix`。Skill 位于该目录的 `skills` 子目录。未设置覆盖目录时，已存在的 `~/.reasonix/skills` 继续维护；设置后仅使用覆盖目录，即使尚未创建也不回退到旧目录。设置页与安装选择展示所选 Environment 的实际规则和路径。当前适配范围为上述本家目录，其他 Agent 别名及个人配置另行处理。目录依据：[Reasonix 配置目录](https://github.com/esengine/DeepSeek-Reasonix/blob/studio/docs/CONFIG_PATHS.md)、[Skills](https://github.com/esengine/DeepSeek-Reasonix/blob/studio/docs/SKILLS.md)。

Kilo 的新旧目录并存时，安装及管理 Agent 的原有选择区分别显示“当前目录”和“兼容目录”，并保留完整路径提示与已有选择。多个路径实际指向同一目录时合并为一个选项和一项写入。跨项目复制按目标项目的当前安装目录建立新关联，目标原有的其他关联继续保留。应用不会因注册表升级自动搬迁旧内容。

仍被 Agent 读取的旧位置使用 `ReadAndMaintain` 规则，只有实际存在的目录进入读取与维护范围。仅用于检测或迁移提示的旧位置继续使用原有规则，不自动进入安装选择。

读取规则依据：[Droid 官方目录说明](https://docs.factory.com/harness/skills#where-skills-live)、[Kilo 官方目录说明](https://kilo.ai/docs/customize/skills)、[Kilo 新旧目录扫描实现](https://github.com/Kilo-Org/kilocode/blob/e08cc5429ae10c2e9ee106c1274edf627e02644d/packages/opencode/src/kilocode/paths.ts)、[Pi 官方说明](https://github.com/badlogic/pi-mono/blob/be14d9732f98fcc33929cf103a92b96afaa6523e/packages/coding-agent/docs/skills.md)。这些规则覆盖表中位置；Agent 自行配置的其他路径仍需按实际配置另行添加。

## 检测、目录状态与关联

### 检测

检测根据已经记录的位置和条件，推测当前 Environment 中是否可能安装了 Agent：

| 状态 | 含义 |
|---|---|
| 已检测到（`Detected`） | 检测位置和必要的专用检测条件已经命中，推测该 Agent 可能已安装 |
| 未检测到（`NotDetected`） | 检测可以完成，但当前没有命中检测条件 |
| 暂时无法判断（`Indeterminate`） | Environment、项目、路径或相关信息暂时无法可靠检查 |

“已检测到”只说明当前 Environment 中的检测条件已经命中。Agent 卸载后留下的目录或其他同名目录都可能造成误判，因此检测结果不是 Agent 已安装并且能够运行的保证。

检测结果用于提示、排序、安装初始选择和界面展示。用户仍可明确选择尚未检测到的用户添加 Agent；已经保存的 Agent ID 不会仅因本次未检测到而被移除。Environment 暂时不可用时，检测结果为“暂时无法判断”（`Indeterminate`）。

### 目录检查

目录检查分别读取当前全局或项目位置中的通用 Skill 目录和 Agent 专用 Skill 目录。目标可读且包含有效 `SKILL.md` 时，该位置确认存在当前 Skill。符号链接、Windows 目录联接（junction）和普通目录使用同一套有效性判断；失效链接、指向文件的目录链接、不可读取目标和缺少有效 `SKILL.md` 的目录返回无效结果。

目录检查只说明一个具体位置的状态。界面将读取方式、目录状态、Agent 可用性和维护异常分开展示。

Eve 的目录型内容可以通过明确的项目来源记录补充读取身份，规则见下文[Eve 专用安装目标](#eve-专用安装目标)。通用目录缺失不影响其他有效安装位置的读取。

### 关联 Agent

关联 Agent 表示在当前 Environment 和 Skill 位置中，按读取规则能够读取某个 Skill 的 Agent。Agent 必须支持这个 Environment 和 Skill 位置，并满足以下条件之一：

- Agent 读取通用 Skill 目录，且该目录中存在当前 Skill；
- Agent 专用 Skill 目录中存在当前 Skill，无论内容通过有效链接还是普通目录提供。

关联关系由 Agent 的读取规则和当前目录检查结果决定，与检测状态无关。专用安装目标同样需要检查实际目标位置，并在关联关系中保留所属 Agent ID。

Skills 页的关联以实际直接安装版本为准。同名库版本与直接版本并存时，读取库版本的 Agent 不计入直接版本；通过链接读取同一直接内容的 Agent 合并到该内容位置。

### 界面展示与筛选

读取通用 Skill 目录的 Agent 数量较多。为了让卡片和详情保持紧凑，界面只展示关联 Agent 中当前已检测到的 Agent；未展示的 Agent 仍然属于关联 Agent。Agent 筛选也使用这组已经检测到的关联 Agent 匹配 Skill。

筛选候选和关联关系分别计算。筛选候选来自当前 Environment 和 Skill 位置中已经检测到的运行时 Agent，即使当前没有 Skill 与它关联，也可以出现在筛选器中。切换或重新加载期间，已经选择的 Agent 可以暂时保留；目标位置确认不支持该 Agent 后，前端清除筛选条件。空结果表示当前筛选条件下没有 Skill，Agent 自身状态仍由检测结果表达。

## Agent 选择与安装位置分组

安装、复制、管理 Agent 和库应用共用目录分组和选择机制。各流程根据自身规则确定可选目标和初始选择，用户确认后再生成实际目录变化。

### 目录分组

普通安装选项按 Agent 对通用目录和专用目录的读取方式分组，Eve 专用目标见下文：

- 读取通用 Skill 目录的 Agent 显示在第一个自动可用信息区；同时读取两类目录的 Agent 也属于这一组；
- 只读取专用 Skill 目录的 Agent 对应“选择后可使用”中的安装选项；
- 同时读取两类目录的 Agent 只有在专用 Skill 目录还能形成独立安装位置时，才会在自动可用信息区下提供“同时写入 Agent 专用 Skill 目录（可选）”设置。

每个安装选项对应一个可以独立选择和写入的 Agent 专用 Skill 目录。多个 Agent 的专用目录指向同一文件系统位置时，后端将它们合并为一个安装选项。界面只显示一个复选框，但保留组内所有 Agent ID；预览和执行阶段也只写入一次。

如果一个合并选项同时包含“只读取专用目录”和“两类目录都读取”的 Agent，该选项只显示在“选择后可使用”区域。其中读取通用 Skill 目录的 Agent 仍然显示在自动可用信息区。

Agent 专用 Skill 目录与当前通用 Skill 目录解析到同一文件系统身份时，后端将该 Agent 视为可直接使用，不再生成单独安装选项或专用目录写入选项。该规则依据实际文件系统身份生效，不依赖保存信息中的路径写法。

安装、复制、管理 Agent、移除和库应用复用相同的目录分组。Agent ID 保留目录的读取者和用户可见归属，目录中的版本由[统一版本选举规则](./skill-lifecycle.md#库应用与版本选举)确定。

### 选择与确认

选择界面统一处理选项展示、当前勾选、展开状态和快照过期后的重新确认。各流程的初始选择如下：

| 流程 | 初始选择依据 |
|---|---|
| 安装 | 入口指定的 Agent、检测结果和当前 Environment 的最近选择 |
| 管理 Agent | 当前 Skill 的直接安装关系 |
| 复制 | 源 Skill 的直接安装关系 |
| 库应用 | 当前 Scope 已保存的 Agent 关联 |

只有普通安装会读取和更新最近选择，具体顺序和保存时机见[安装初始选择与最近选择](#安装初始选择与最近选择)。

管理 Agent 时，应用分别显示已有链接、副本、失效链接和目录冲突。这些状态不改变按读取方式确定的选项分组。既有安装项的识别与保护规则见[现有目录与归属](./skill-lifecycle.md#现有目录与归属)。

安装请求可以携带注册表中尚不存在的 Agent ID。应用保留原始 ID，并在 Agent 选择界面说明本次无法处理这些 Agent。未知 Agent 不显示复选框，也不参与检测分组、安装位置合并和安装方式计算；用户无需在当前流程中手动移除它们，它们不会阻止当前 Skill 的安装，其他有效 Agent 安装项也可以继续执行。

复制使用与安装相同的 Agent 信息、安装选项和选择请求。用户确认的关联应用到同一目标 Environment 中的全部目标项目，目标项目已有的其他 Agent 关联继续保留。跨 Environment 复制时，选择界面不展示来自源 Environment 的 Agent 检测状态和目录；后端根据每个目标项目的实际目录生成写入计划。

物理身份和写入安全见[执行与恢复](./execution-and-recovery.md)；管理 Agent 的业务结果见[Skill 生命周期](./skill-lifecycle.md)。

## 安装初始选择与最近选择

安装向导按照以下顺序生成 Agent 初始选择：

1. 安装入口通过通配符选择 Agent 时，使用当前位置全部可用的 Agent；
2. 安装入口明确指定 Agent ID 时，使用这些 Agent；
3. 入口未指定 Agent、且当前 Environment 和 Skill 位置只检测到一个 Agent 时，采用该 Agent；
4. 入口未指定 Agent、且检测到多个 Agent 时，从当前 Environment 的 `lastSelectedAgents` 恢复仍然有效的 Agent；没有历史时不预选需要写入专用目录的 Agent；
5. 入口未指定 Agent、且没有检测到 Agent 时，在当前有效 Agent 中采用 `claude-code`、`opencode` 和 `codex`。[参考版本的 CLI 默认列表](https://github.com/vercel-labs/skills/blob/v1.13.1/src/agents/definitions.ts#L936-L942)还包含 `grok`。

入口通过通配符或具体 ID 指定 Agent 时，应用不读取或更新最近选择。读取通用 Skill 目录的 Agent 自动可用，不需要用户勾选，也不会因为自动可用而勾选其可选的专用目录；其余选项按照目录分组和当前可用条件预选。

普通安装中，用户在 Agent 选择页确认并进入安装确认步骤时，应用把当前 `skills` CLI 能够识别的内置 Agent 写入当前 Environment 的全局 `lastSelectedAgents`。该字段记录最近确认的安装选择，不表示安装已经成功。

全局安装和项目安装共用这份最近选择。用户添加的 Agent、Eve 专用目标、额外写入 Agent 自己目录的可选项和安装方式不写入该字段。CLI 已移除 `iflow-cli`，因此即使用户选择了 iFlow，应用也会从写入的 ID 列表中排除它。

应用会忽略历史中已经无效或无法识别的 Agent ID，但不会为了清理历史而单独改写 lock。读取历史失败时，向导仍允许用户选择目标；保存历史失败时，本次安装仍可继续。Agent 注册表或目录状态变化导致选择快照过期时，用户需要根据最新选项重新确认。

旧版 `defaultTargetAgents` 不参与安装初始选择或 Agent 删除。该字段的保留和迁移规则见[skills CLI 参考与兼容](./skills-cli-reference.md#全局-lock)。

## Eve 专用安装目标

Eve 使用专用目标模型。在识别为 Eve 的项目中，用户可以选择：

- `eve:root`：项目根 Agent；
- `eve:<subagent>`：已经发现的具名子 Agent。

Eve 目标沿用 Eve 的 Agent ID，并将根 Agent 或子 Agent 作为本次操作的具体位置。安装内容从已准备的 Skill 内容派生，项目 lock 保存目标位置。后续读取依据明确记录匹配实际位置，可以在不修改文件的情况下识别缺少 `name` 的 Eve 内容；无记录或匹配有歧义时保留诊断。

派生内容保留字符串 `name`、`description`、`license`，字符串或数字 `version`，以及 `compatibility` 和对象类型的 `metadata`，其中 metadata 的嵌套结构保持原样。Eve 按自身规则消费字段；[当前官方实现](https://github.com/vercel/eve/blob/f5b36b3da5e84c233eccc2fa7151a4472cdd6934/packages/eve/src/internal/helpers/markdown.ts)会忽略未消费的字段，metadata 含非字符串值时忽略整个 metadata 字段。旧版 CLI 安装中缺失 name 的内容继续按明确项目记录读取。

Eve 维护支持目录型安装。明确记录的 Skill 目录缺失时的恢复条件和入口由更新流程负责，见[Skill 生命周期](./skill-lifecycle.md#更新)；恢复不重建 Agent 定义。单文件安装的限制和更新范围同样见该文档。

全局安装使用普通 Agent 目标。兼容字段的编码规则见[skills CLI 参考与兼容](./skills-cli-reference.md)。

## Skill 库的 Agent 选择

读取通用 Skill 目录的 Agent 可以通过该目录使用库成员。库管理界面只为同时满足以下条件的 Agent 提供专用目录选择：

- 只读取 Agent 专用 Skill 目录；
- 使用标准 Skill 内容，无需转换；
- 支持通过链接读取内容。

同一 Scope 应用的全部库共用这组选项。多个 Agent 解析到同一物理目录时，合并为一个选项并保留全部 Agent 身份。需要复制或转换内容的 Agent 通过直接安装流程取得 Skill。

管理直接安装 Skill 的 Agent 时，复选框只表示直接安装版本是否关联该目录。目录当前指向任一已知库版本时，复选框不选中，界面单独说明它正在使用库版本；较低优先级库的链接也按库版本识别。关联变化后的目录结果见[库应用与版本选举](./skill-lifecycle.md#库应用与版本选举)。

库应用中新增、保留和取消 Agent 选择分别处理：

| 操作 | 规则 |
|---|---|
| 新增选择 | Agent 必须满足当前读取方式和目录能力；未知 ID 不能作为新关联加入 |
| 保留已有选择 | 当前不再可选的 Agent 继续保留并显示原因；调整其他库设置时仍可保存这些已有 ID |
| 取消选择 | 用户明确取消后移除应用记录中的关联，并按当前能够定位的目录清理已知库链接 |

取消关联时，系统保留其他 Agent 仍需使用的版本，以及用户自行替换的内容。当前目录或已知旧路径都无法解析时，旧文件可能残留；系统不维护位置历史，也不会因此永久阻止取消关联或删除库。未检测到 Agent 不会自动取消已保存的选择。

自定义 Agent 被库应用选择后，仍可修改显示名称和检测设置。用户先从当前可见的引用位置取消选择，才能修改 Agent ID、全局或项目读取位置，或者删除该 Agent。

引用检查只覆盖当前可见的 Environment。暂时不可访问的 Environment 中的引用和定义变化后无法定位的旧文件，不属于本次操作能够确认的清理范围。

## 删除用户添加的 Agent 信息

删除用户添加的 Agent 信息前，应用展示已经确认的相关目录、Skill 数量和后续管理影响，并要求输入 Agent ID 二次确认。

删除操作只移除 Skill Deck 保存的 Skill 读取位置和 Agent 检测位置，目录中的 Skill 文件和 lock 中的历史字段继续保留。

删除流程会列出选择该 Agent 的 Skill 库应用。用户从这些位置取消选择后，可以继续删除 Agent 信息。
