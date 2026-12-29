# Skill Deck 文档

## 按用户操作查找实现和测试

| 用户操作 | 行为与实现 | 优先验证 |
|---|---|---|
| [粘贴命令、手动选择后重试](./product.md#粘贴命令与手动选择) | [选择规则](../src/lib/source-discovery/source-selection.ts)中的 `reconcileSelection` 由[安装向导](../src/components/skills/add-skill/SourceStep.tsx)和[添加库成员](../src/components/library/useLibraryAddFlow.ts)共用 | 预选看[规则测试](../src/lib/source-discovery/__tests__/source-selection.test.ts)。主动清空后重试看[向导](../src/components/skills/add-skill/__tests__/SourceStep.test.tsx)和[库](../src/components/library/__tests__/LibraryAddDialog.test.tsx)的 `clear=true` 用例 |
| [安装同名 Skill 或沿用旧目录](./skill-lifecycle.md#安装) | [SkillPathObserver](../src-tauri/src/application/skill_paths.rs) 分别处理历史目录读取和安装冲突 | 在同一文件查找 `distinct_legacy_directories`，再用[批量安装测试](../src-tauri/src/test_support/update_lifecycle/directory_ownership.rs)中的 `native_normalized_batch` 核对两种顺序 |
| [确认移除前副本发生变化](./execution-and-recovery.md#skill-变更的执行流程) | [目录核对](../src-tauri/src/application/scope_skill_placements.rs)识别无名称副本，[移除预览](../src-tauri/src/application/remove.rs)记录完整内容摘要 | [原生工作流测试](../src-tauri/src/test_support/update_lifecycle/directory_ownership.rs)中的 `native_remove_rechecks_lost_name_after_preview` 覆盖名称消失和长正文末尾变化 |
| [添加库成员时预览过期](./skill-lifecycle.md#添加成员) | [库工作区](../src/lib/libraries/workspace.ts)按[添加操作和预览序号](../src/lib/libraries/add.ts)领取一次确认，[弹窗](../src/components/library/useLibraryAddFlow.ts)展示待核对的内容 | [弹窗组合测试](../src/components/library/__tests__/LibraryAddDialog.test.tsx)核对过期、刷新失败和重新确认发出的请求，[工作区测试](../src/lib/libraries/__tests__/workspace.test.ts)核对重复点击和部分成功 |
| [退役成员保留、清理或重新激活](./skill-lifecycle.md#移除与重新激活) | [成员写入](../src-tauri/src/application/skill_libraries.rs)准备目标目录摘要，[清理流程](../src-tauri/src/application/library_membership.rs)盘点应用与恢复记录 | [成员生命周期](../src-tauri/src/application/skill_libraries/tests/retirement.rs)核对原目录和[完整旧快照](../src-tauri/crates/environment-engine/src/payload/installed.rs)，[Worker 事务测试](../src-tauri/crates/environment-engine/tests/library.rs)检查额外文件和中断恢复，[重启恢复](../src-tauri/src/test_support/library_recovery.rs)核对已发布的链接 |
| [CLI 安装后跟踪上游或固定提交](./skills-cli-reference.md#项目-lock-与-eve-安装位置) | [记录读取](../src-tauri/src/application/collection_records.rs)区分安装提交与获取引用，[写入保护](../src-tauri/crates/environment-engine/src/lock.rs)识别显式摘要范围 | 按[真实 CLI 测试](./testing.md#第三方-cli-安装兼容)运行 `native_cli_v2_`，再核对[复制预览](../src-tauri/src/application/copy.rs)对空值声明的处理 |
| [新增内置 Agent 并记录选择](./agent-model.md#安装初始选择与最近选择) | [名录](../src-tauri/src/core/builtin_agent_catalog.rs)声明历史资格，[确认安装选择](../src-tauri/src/application/install_agent_selection.rs)筛选实际 ID | [CLI 名录对照](../src-tauri/src/test_support/native_workflow.rs)中的 `native_cli_v2_supports_builtin_history_ids` 核对主 ID，路径和安装分组另看[选择测试](../src-tauri/src/application/agent_selection.rs) |
| [两类更新的确认和取消](./execution-and-recovery.md#会话与内容有效期) | [更新登记表](../src-tauri/src/application/update_preparation.rs)核对申请许可前后的登记 | [更新测试](../src-tauri/src/application/update.rs)中的 `confirmation_cannot_consume` 覆盖同 ID 替换与跨类型确认 |
| [判断整库是否已是最新](./update-checking.md) | [后端选择检查范围](../src-tauri/src/application/update_records.rs)，[库工作流](../src/workflows/library-update.ts)保留排除原因，[库摘要](../src/lib/libraries/update-summary.ts)核对当前版本和有效期 | [下载记录](../src-tauri/src/test_support/library_download_workflow.rs)和[汇总测试](../src/lib/libraries/__tests__/update-summary.test.ts)覆盖历史记录、成员替换和证据到期 |

定向测试命令见[贡献指南](../CONTRIBUTING.md#定向测试)，最终检查按[改动类型](./testing.md#按改动类型选择验证)选择。

## 主题文档

| 文档 | 主要内容 |
|---|---|
| [产品行为与交互](./product.md) | 页面能力、用户流程和反馈规则 |
| [领域词汇](../CONTEXT.md) | 核心概念、边界和统一术语 |
| [Agent 模型](./agent-model.md) | 读取位置、检测、关联和选择规则 |
| [Environment 与项目](./environments-and-projects.md) | 管理位置、项目记录、路径与数据归属 |
| [Skill 生命周期](./skill-lifecycle.md) | 来源、安装、维护、库成员和库应用 |
| [更新检查](./update-checking.md) | 版本比较、缓存、重试、限流和凭据 |
| [系统架构](./architecture.md) | 系统边界、模块职责和平台实现 |
| [执行与恢复](./execution-and-recovery.md) | 内容准备、写入、取消和恢复协议 |
| [skills CLI 参考与兼容](./skills-cli-reference.md) | 参考版本、共享数据格式和兼容差异 |
| [测试与验证规范](./testing.md) | 测试分层、覆盖范围和平台要求 |
| [贡献指南](../CONTRIBUTING.md) | 参与方式、本地开发、检查与 PR 提交 |
| [架构决策记录](./adr/) | 已接受的设计取舍及其依据 |
