# Frontend-TUI Specification

> The ratatui terminal frontend for the harness, and the plugin model for it. Companion to
> the harness spec. A frontend is a **peer** over the harness event stream + `AgentHandle` —
> it depends on `harness-core`, never the reverse. This document is implementable as-is;
> crate versions and exact compile details are left to the implementer.

---

## 1. Scope & principles

- The **frontend owns the shell**: the event loop, the screen zones, focus, and the panel
  set. A **panel owns everything inside the rectangle it is handed** (raw ratatui, any
  widget). The frontend never abstracts ratatui away.
- The built-in UI (conversation view, agent-tree sidebar, status bar) is written against the
  **same** `Panel` API plugins use. If the chrome can be built on it, plugins can too.
- **Elm flow, not Elm centralization.** Each panel is its own little TEA component (its struct
  is the model, `update` is update, `draw` is view). The runtime is the router that owns the
  unidirectional flow. There is **no** central `Msg` enum — that would be a closed enum
  incompatible with open third-party panels (the same reason harness events are open).
- **CQRS, mirroring the harness.** Panels/plugins submit **commands** (open/close/focus/…);
  the runtime applies them at the frame boundary and broadcasts the resulting **events**
  (`PanelOpened`, …). Command-in, event-out — the `Signal`/`Event` shape one layer down.
- **Projection rule.** A panel is a reducer over the event stream plus its own local input
  state. It never reads harness state directly; it folds events and submits actions.

---

## 2. Crate layout

```
frontend-tui/        # runtime + traits + built-in panels (depends on harness-core)
plugin-subagent/     # example plugin crate: researcher tool (harness half) + SubAgentUi (frontend half)
```

A **plugin crate** the user drops into their binary typically ships **both halves** — harness
middleware/tools *and* a frontend `Plugin` — wired at their two separate builders. The halves
communicate only through shared `Event` types (one emits, the other reacts), never by direct
call, so a half-installed plugin degrades to inert rather than breaking.

Within `frontend-tui`, `Event` is the frontend enum below; the harness `Event` trait is
re-exported as **`HarnessEvent`** to avoid the name clash.

---

## 3. The event model  ← the load-bearing decision

One enum, three sources, two dispatch modes:

```rust
pub enum Event {
    /// Harness observation stream. BROADCAST to every plugin and panel.
    Harness(Arc<dyn HarnessEvent>),
    /// Frontend-internal lifecycle. BROADCAST to every plugin and panel.
    Tui(TuiEvent),
    /// Terminal input. DIRECTED: modal-top or focused panel first, then bubbles.
    Input(InputEvent),
}

pub enum TuiEvent {
    PanelOpened(PanelId),
    PanelClosed(PanelId),
    FocusChanged { from: Option<PanelId>, to: Option<PanelId> },
    Tick,                              // periodic; drives spinners / animation
    Message(Box<dyn Message>),         // OPEN escape hatch: plugin-defined panel↔panel messages
}

pub enum InputEvent {
    Key(crossterm::event::KeyEvent),
    Mouse(crossterm::event::MouseEvent),
    Paste(String),
}

/// Open, downcastable panel↔panel message (the TuiEvent::Message payload).
pub trait Message: std::any::Any + Send { fn as_any(&self) -> &dyn std::any::Any; }
```

`TuiEvent` is a closed control set with **one** open variant (`Message`) — same rule as
harness events. Custom UI messages ride `Message`, not new variants.

### The crossterm split (explicit, on purpose)
The runtime reads `crossterm::event::Event` and splits it by dispatch semantics:

| crossterm variant | becomes | why |
|---|---|---|
| `Key`, `Mouse`, `Paste` | `Event::Input(..)` → **directed** dispatch | goes to one panel, can be **consumed** and bubble |
| `Resize(w, h)` | **consumed by the runtime**: mark relayout + redraw; NOT a panel event | immediate mode hands every panel a fresh `area` each frame, so no panel needs to *handle* resize |
| `FocusGained` / `FocusLost` | **consumed by the runtime** (pause/resume redraw, or ignore); NOT dispatched | terminal-level focus, no per-panel meaning |

Bundling these (as crossterm does) would force the router to special-case variants inside one
dispatch path. Splitting at ingestion keeps each dispatch path uniform: `Harness`/`Tui`
broadcast, `Input` directs.

---

## 4. Dispatch & the runtime loop

- **Broadcast** (`Harness`, `Tui`): delivered to every plugin, then every panel, in
  registration order. Return value ignored.
- **Directed** (`Input`): if any `Modal` panel is open, only the **top modal** receives it
  (modals capture input). Otherwise the **focused** panel receives it; if it returns
  `Handled::Ignored`, the event bubbles to global bindings (Tab = cycle focus, `q` = quit,
  etc.). Plugins never receive `Input`.
- **Tab / focus**: Tab cycles focus among focusable, non-modal panels; opening a modal focuses
  it; closing it restores prior focus.

```rust
// one async task; panels need not be Send
loop {
    tokio::select! {
        Some(he) = harness_rx.recv() => broadcast(Event::Harness(he));
        Some(ce) = crossterm_rx.next() => match ce {
            Key(k)    => direct(Event::Input(InputEvent::Key(k))),
            Mouse(m)  => direct(Event::Input(InputEvent::Mouse(m))),
            Paste(s)  => direct(Event::Input(InputEvent::Paste(s))),
            Resize(..) => dirty = true,                  // runtime-only
            FocusGained | FocusLost => {}                // runtime-only
        },
        _ = tick.tick() => broadcast(Event::Tui(TuiEvent::Tick)),
    }

    apply_commands(&mut runtime);   // open/close/focus/emit/harness/quit; emits TuiEvent::*
    if dirty || events_happened {
        terminal.draw(|f| {
            for (panel, rect, focused) in layout(&runtime) { panel.draw(f, rect, focused); }
            // modals drawn last, centered, on top
        });
    }
}
```

`broadcast`/`direct` call `plugin.update` / `panel.update`; both may queue commands via their
context. Commands are applied *after* dispatch (never mid-iteration), then lifecycle events are
emitted, then the frame is drawn.

---

## 5. Traits & types

```rust
// ── PLUGIN: frontend registration unit. Reacts to broadcast events; spawns top-level panels.
pub trait Plugin {
    fn update(&mut self, event: &Event, cx: &mut PluginContext);   // never draws
}

// ── PANEL: a live, drawable component. Its struct is its model; update = update; draw = view.
pub trait Panel {
    fn placement(&self) -> Placement;
    /// Return value matters only for Event::Input (bubbling); ignored for broadcasts.
    fn update(&mut self, event: &Event, cx: &mut PanelContext) -> Handled;
    fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool);
}

pub enum Handled { Consumed, Ignored }

pub enum Placement {
    Main,                                       // central content (conversation by default)
    Sidebar { side: Side, width: Constraint },
    Modal,                                      // centered overlay; captures input; stackable
    Status,                                     // one-line bar at the bottom
}
pub enum Side { Left, Right }

pub struct PanelId(u64);   // opaque, runtime-allocated
```

### Contexts
Both carry the shared `HarnessBridge` — the single action-out seam to the harness. Context
methods **queue commands** (applied at the frame boundary) but return ids synchronously so a
spawner can hold what it opened.

```rust
pub struct PluginContext<'a> { /* runtime-backed */ }
impl PluginContext<'_> {
    pub fn open(&mut self, panel: Box<dyn Panel>) -> PanelId;
    pub fn close(&mut self, id: PanelId);
    pub fn harness(&self) -> &HarnessBridge;
}

pub struct PanelContext<'a> {
    pub id: PanelId,                 // this panel's id
    pub bound: Option<AgentId>,      // the agent this panel is about, if any
    /* runtime-backed */
}
impl PanelContext<'_> {
    pub fn open(&mut self, panel: Box<dyn Panel>) -> PanelId;
    pub fn close(&mut self, id: PanelId);          // any id you hold…
    pub fn close_self(&mut self);                  // …or yourself (sugar for close(self.id))
    pub fn focus(&mut self, id: PanelId);
    pub fn emit(&mut self, message: Box<dyn Message>);   // → broadcast as Tui(Message)
    pub fn harness(&self) -> &HarnessBridge;
}
```

**Id ownership rule:** a panel may only `close` ids it was *given* (ones it opened, or its
own). There is no "list all panels" — no panel can reach across the tree and close strangers.

### HarnessBridge (action-out only)
The UI submits **actions** to the harness; it does **not** write into the harness `Event`
stream (that is observation-in, and writing to it would corrupt replay).

```rust
pub struct HarnessBridge { /* handle into the harness runtime */ }
impl HarnessBridge {
    pub fn cancel(&self, agent: AgentId);
    pub fn send(&self, agent: AgentId, content: Content);   // → Signal::Deliver on that inbox
    pub fn snapshot(&self, agent: AgentId) -> Option<Arc<HistorySnapshot>>;
}
```

### Builder / entry point
```rust
Tui::builder()
    .plugin(Box::new(SomePlugin))               // frontend plugins
    .panel(Box::new(ConversationPanel::new(root_id)))   // startup panels
    .build(&harness)                            // borrows the Harness for the bridge
    .run().await?;                              // owns the terminal + event loop
```

---

## 6. Required harness-side addition

`HarnessBridge` must resolve an arbitrary **live** `AgentId` to act on it. The runtime already
tracks live agents (cancel tree + live count), so expose read access:

```rust
// harness-core
impl Harness {
    pub fn agent(&self, id: AgentId) -> Option<AgentRef>;   // live agents only
}
pub struct AgentRef { /* … */ }
impl AgentRef {
    pub fn cancel(&self);
    pub fn address(&self) -> Address;                 // for Signal::Deliver
    pub fn snapshot(&self) -> Arc<HistorySnapshot>;
}
```
This is the only harness change the TUI requires — the same shape as `subscribe()`: a query
into what the runtime already knows.

---

## 7. Built-in panels (shipped by `frontend-tui`)

All are ordinary `Panel`s, provided so a default app works out of the box:
- **`ConversationPanel`** (`Main`) — folds the bound agent's `MessageAppended` / `TextDelta`
  into a scrollable transcript; the text input at the bottom sends via `HarnessBridge::send`.
- **`AgentTreePanel`** (`Sidebar`) — folds `AgentSpawned { parent }` / `AgentFinished` into a
  live spawn tree.
- **`StatusBar`** (`Status`) — turn/usage/agent-count from the event stream.

---

## 8. Worked example: `plugin-subagent`

A single crate providing a **researcher sub-agent tool** (harness half) and a **modal UI** for
it (frontend half).

### 8.1 Harness half — the tool
The sub-agent tool is just `agent_as_tool` from core: when the model calls it, core spawns a
child agent (emitting `AgentSpawned { parent: Some(..) }`), runs it, and returns its output.

```rust
// plugin-subagent/src/lib.rs
use harness_core::*;
use std::sync::Arc;

pub fn researcher_tool(provider: Arc<dyn Provider>) -> Arc<dyn Tool> {
    let researcher = Agent::new(provider, Arc::new(Chat)); // + its own tools if desired
    agent_as_tool(
        "researcher",
        serde_json::json!({
            "type": "object",
            "properties": { "input": { "type": "string", "description": "what to research" } },
            "required": ["input"]
        }),
        researcher,
    )
}
```

### 8.2 Frontend half — the plugin + modal
The plugin watches for sub-agent spawns and opens a modal bound to the new `AgentId`. The
modal folds that agent's stream, maps keys onto `cancel`/`send`, and self-closes when the
agent finishes. The core TUI knows about neither type.

```rust
// plugin-subagent/src/ui.rs
use frontend_tui::*;
use harness_core::event::{AgentSpawned, AgentFinished, TextDelta};
use harness_core::{content::Text, AgentId};
use crossterm::event::{KeyCode, KeyModifiers};

/// Opens a modal whenever a sub-agent is spawned. Never draws.
pub struct SubAgentUi;
impl Plugin for SubAgentUi {
    fn update(&mut self, event: &Event, cx: &mut PluginContext) {
        if let Event::Harness(e) = event {
            if let Some(s) = e.as_any().downcast_ref::<AgentSpawned>() {
                if s.parent.is_some() {
                    cx.open(Box::new(SubAgentModal::new(s.id)));
                }
            }
        }
    }
}

struct SubAgentModal { agent: AgentId, lines: Vec<String>, input: String }
impl SubAgentModal {
    fn new(agent: AgentId) -> Self { Self { agent, lines: Vec::new(), input: String::new() } }
}
impl Panel for SubAgentModal {
    fn placement(&self) -> Placement { Placement::Modal }

    fn update(&mut self, event: &Event, cx: &mut PanelContext) -> Handled {
        match event {
            // fold ONLY this sub-agent's stream
            Event::Harness(e) if e.agent() == self.agent => {
                if let Some(d) = e.as_any().downcast_ref::<TextDelta>() {
                    self.push(&d.text);
                } else if e.as_any().is::<AgentFinished>() {
                    cx.close_self();               // done → close
                }
                Handled::Ignored                    // broadcast
            }
            Event::Input(InputEvent::Key(k)) => match k.code {
                KeyCode::Esc => { cx.close_self(); Handled::Consumed }
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    cx.harness().cancel(self.agent); Handled::Consumed
                }
                KeyCode::Enter => {
                    let text = std::mem::take(&mut self.input);
                    cx.harness().send(self.agent, vec![Box::new(Text { text })]);
                    Handled::Consumed
                }
                KeyCode::Backspace => { self.input.pop(); Handled::Consumed }
                KeyCode::Char(c)   => { self.input.push(c); Handled::Consumed }
                _ => Handled::Ignored,
            },
            _ => Handled::Ignored,
        }
    }

    fn draw(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        // Block::bordered().title(format!("researcher #{}", self.agent));
        // top: Paragraph of self.lines (scrolled to bottom, wrapped)
        // bottom: one-line input showing self.input (+ cursor when `focused`)
        // all raw ratatui inside `area`
    }
}
```

### 8.3 Wiring both halves (user's binary)
```rust
// plugin-subagent/src/lib.rs — optional convenience so the plugin can't be half-installed
pub use ui::SubAgentUi;
pub fn install(agent: Agent, tui: &mut TuiBuilder, provider: Arc<dyn Provider>) -> Agent {
    tui.plugin(Box::new(SubAgentUi));            // frontend half
    agent.tool(researcher_tool(provider))        // harness half
}
```

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let provider = Arc::new(provider_anthropic::Anthropic::from_env());

    let mut tui = Tui::builder();
    let agent = plugin_subagent::install(
        Agent::new(provider.clone(), Arc::new(Chat)),
        &mut tui,
        provider.clone(),
    );

    let harness = Harness::builder().build();
    let root = harness.spawn(agent, "Research the history of Rust and summarize.")?;

    tui.panel(Box::new(ConversationPanel::new(root.id)))
       .build(&harness)
       .run()
       .await
}
```

Flow: the model calls `researcher` → core spawns the child and emits `AgentSpawned{parent}` →
`SubAgentUi` opens a `SubAgentModal` bound to that id → the modal streams the child's
`TextDelta`s, Ctrl-C cancels it, Enter sends it a message, and `AgentFinished` self-closes it.
No new harness or frontend machinery — just the tool, the plugin, and the shared event stream.

---

## 9. Acceptance criteria

1. `Harness`/`Tui` events broadcast to all plugins+panels; `Input` goes to the focused panel
   (or top modal) and bubbles to globals on `Ignored`.
2. Crossterm `Resize` triggers relayout+redraw and is **not** delivered to panels; `Key`/
   `Mouse`/`Paste` are delivered as `Event::Input`.
3. Context `open` returns a `PanelId` synchronously; the panel appears next frame and a
   `TuiEvent::PanelOpened` is broadcast. `close`/`close_self` remove it and broadcast
   `PanelClosed`.
4. A panel can only close ids it holds; there is no global panel enumeration.
5. A modal captures input while open and restores focus on close.
6. `HarnessBridge::cancel/send/snapshot` resolve a live `AgentId` via `Harness::agent`; the
   UI never emits into the harness event stream.
7. The `plugin-subagent` example: calling the `researcher` tool opens a modal that streams the
   sub-agent, cancels on Ctrl-C, sends on Enter, and self-closes on `AgentFinished` — with the
   frontend core unaware of either plugin type.
8. Built-in `ConversationPanel`/`AgentTreePanel`/`StatusBar` are implemented as ordinary
   `Panel`s (proving the API is sufficient for the chrome).
```
