//! M0 probe of the nsh components Helm's workbench depends on, in one
//! window: Markdown with a GFM table and an alert, a syntax-highlighted
//! diff, the code editor, a terminal fed with ANSI output, a draggable
//! split and a context menu.
//!
//! ```bash
//! cargo run -p helm-app --example component_probe
//! ```

use std::time::Duration;

use helm_terminal::GhosttyEmulator;
use nsh_base::{
    Terminal, TerminalApi, Theme, context_menu, diff_view, editor, h_resizable,
    menu_item, resizable_panel, terminal, text_view, theme, v_resizable,
};
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;
use nsh_platform_linux as platform;

/// A reply as an agent writes it.
const REPLY: &str = "## 原因

分页查询缺少**稳定的排序键**，第二页会重复第一页的末尾。

| 文件 | 改动 |
|---|---|
| `orders/list.ts` | +38 −21 |
| `orders/list.test.ts` | +54 |

> [!WARNING]
> 旧的游标链接在升级后会失效。

```rust
fn page(offset: u32) -> Query {
    Query::new().order_by(\"created_at\").then_by(\"id\").offset(offset)
}
```
";

/// The file before the agent's edit.
const OLD: &str = "fn page(offset: u32) -> Query {\n    Query::new().order_by(\"created_at\").offset(offset)\n}\n";
/// The file after the agent's edit.
const NEW: &str = "fn page(offset: u32) -> Query {\n    Query::new()\n        .order_by(\"created_at\")\n        .then_by(\"id\")\n        .offset(offset)\n}\n";
/// What the terminal shows: a prompt, 256 and true colors, wide
/// characters, styles and a box-drawing table.
const SHELL: &str = concat!(
    "\x1b]2;cargo test\x07",
    "\x1b[1;32m➜\x1b[0m \x1b[36mhelm\x1b[0m cargo test\r\n",
    "   \x1b[1;32mCompiling\x1b[0m helm-terminal v0.1.0\r\n",
    "\x1b[32mtest result: ok.\x1b[0m 5 passed; 0 failed\r\n",
    "\x1b[38;5;208m256 色\x1b[0m \x1b[38;2;194;84;45m真彩色 #c2542d\x1b[0m ",
    "\x1b[1m粗体\x1b[0m \x1b[3m斜体\x1b[0m \x1b[4m下划线\x1b[0m \x1b[7m反色\x1b[0m\r\n",
    "┌──────┬──────┐\r\n│ 中文 │ ok   │\r\n└──────┴──────┘\r\n",
    "\x1b[1;32m➜\x1b[0m \x1b[36mhelm\x1b[0m ",
);

/// The probe window.
#[component]
fn ComponentProbe() -> impl IntoElement {
    match Theme::from_json(include_str!("../themes/terracotta.json")) {
        Ok(palette) => set_tokens(palette),
        Err(error) => tracing::error!("theme failed to parse: {}", error),
    }
    // Every terminal below runs on libghostty instead of nsh's emulator.
    provide_context(GhosttyEmulator::factory());
    let shell = component_ref::<Terminal>();
    // The terminal runs no program: Helm's daemon will feed it PTY output
    // the same way.
    set_timeout(Duration::from_millis(500), move || {
        if let Some(api) = shell.api::<TerminalApi>() {
            api.write(SHELL.to_owned());
        }
    });
    app_window().id("main").content(move || {
        h_resizable()
            .flex_1()
            .bg(move || theme().background)
            .text_color(move || theme().foreground)
            .child(
                resizable_panel()
                    .size(px(460.0))
                    .size_range(px(240.0)..px(800.0))
                    .child(
                        context_menu()
                            .popup_style(|s| {
                                s.p(px(4.0))
                                    .rounded(px(8.0))
                                    .bg(move || theme().popover)
                                    .border_1()
                                    .border_color(move || theme().border)
                            })
                            .trigger(
                                scroll().flex_1().child(
                                    text_view().markdown(REPLY).p(px(16.0)),
                                ),
                            )
                            .child(
                                menu_item()
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .child(text("复制")),
                            )
                            .child(
                                menu_item()
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .child(text("在检查器中打开")),
                            ),
                    ),
            )
            .child(
                resizable_panel().child(
                    v_resizable()
                        .flex_1()
                        .child(
                            resizable_panel().child(
                                diff_view()
                                    .old_value(OLD)
                                    .new_value(NEW)
                                    .language("rust")
                                    .flex_1(),
                            ),
                        )
                        .child(
                            resizable_panel().child(
                                editor()
                                    .default_value(NEW)
                                    .language("rust")
                                    .line_numbers(true)
                                    .flex_1(),
                            ),
                        )
                        .child(
                            resizable_panel().child(
                                terminal().component_ref(&shell).flex_1(),
                            ),
                        ),
                ),
            )
    })
}

fn main() -> impl std::process::Termination {
    tracing_subscriber::fmt::init();
    platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<ComponentProbe>()),
        platform::AppOptions {
            title: "Helm component probe".to_owned(),
            app_id: "dev.helm.Probe".to_owned(),
            size: (1280, 820),
            ..Default::default()
        },
    )
}
