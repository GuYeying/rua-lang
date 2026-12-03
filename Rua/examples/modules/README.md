# 模块布局与可见性

```
game.rua            → 模块 game（本体）
game/entity.rua     → 模块 game.entity（子模块）
```

没有 `mod.rs`，也不需要 `mod` 声明；`game.rua` 不存在时子模块照样能用。

| 文件 | 演示什么 | 结果 |
| --- | --- | --- |
| `ok.rua` | `use game;` + `use game::entity::Entity;` | 通过，3 个模块 |
| `bad_private.rua` | 引入没写 `pub` 的 `Hidden` | error：`game::entity::Hidden` 是私有的 |
| `modrs/main.rua` | Rust 风格的 `game/mod.rua` | error：模块未找到，附改名建议 |

```powershell
cargo run -q -p rua-cli -- check examples\modules\ok.rua
```
