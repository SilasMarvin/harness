# core-war

Two teams of agents fight over one runtime. Red scores while its troops stay alive, Blue scores by
cancelling them, and every agent's tools are runtime operations (`spawn`, `ps`, `cancel`,
`interrupt`, `whisper`), so the game board is the runtime's agent tree and the rules are its
cancellation guarantees.

## What makes it work

- `Cx::spawn(agent, Lifetime::Agent)` or `Lifetime::Detached`: an attached troop dies with its
  parent, a detached one survives it. Cancelling a Red parent collapses its whole attached subtree in one
  call; the screen shows the cause of each death from `AgentFinished::cancel_cause`
  (`Cancelled` vs `ParentFinished`).
- `Cx::cancel(id)` and `Cx::interrupt(id, note)`: a Blue cancel charges for 3 s inside the tool chain,
  and a Red interrupt during the charge cancels that tool call without killing the hunter. An
  interrupt also cuts a hunter's model call short, so it forgets the order it was acting on.
- `RuleBook`, one `Middleware<ToolCall>` on the `Harness`: no friendly fire, commanders are
  protected, Red cannot cancel, Blue cancels charge, at most 3 live children per agent, and Red
  pays for every spawn that succeeds. Every agent's `Turns::max_tool_concurrency` of 1 runs its
  tool calls one at a time, so a reply with several spawns cannot slip past the fan-out and an
  agent charges one cancel at a time.
- The `Arena` (the referee's record) is handed to the five tools and to `RuleBook` when they are
  built; nothing is looked up at run time.
- `harness_middleware::Budget` on the spawn and model chains: a hard cap of 12 live agents shared
  by both teams (filling the arena starves the enemy), trees at most three troops deep below a
  commander, and a 400k-token budget for the match. The agents are told all three.
- `Harness::reserve_inbox` / `Cx::reserve_inbox`: each agent's id is reserved and registered with the referee
  before it is spawned, and a troop's orders are sent into its reserved inbox before it exists.
- `Service::new(Arc::new(Chat::new(turns)))` with `delivery_message`: every agent sleeps on its
  inbox; orders and whispers wake it, labelled with their real sender, and `Turns::max_turns`
  caps the model calls one delivery may take (8 for a commander, 4 for a troop). Old age is `Endpoint::close_inbox` plus
  `interrupt`, so the troop finishes and its attached children die with `ParentFinished`.
- `Harness::subscribe(capacity)`: the referee's tree and its activity column come from the event stream.
  The same tree, uncolored, is what the agents get from `ps`.

## Run

```sh
HARNESS_MODEL=<commander model> HARNESS_FAST_MODEL=<troop model> \
  cargo run -p core-war -- [--rounds 2] [--secs 60]
```

[`examples/README.md`](../../examples/README.md) lists the environment variables. An agent plays
only as often as its model answers, so take models that answer within a few seconds, or longer
rounds. In a terminal the screen redraws once a second; piped, it prints the log as it happens and
the tree every ten seconds. `cargo test -p core-war` plays scripted rounds offline.

## Observed

Observed 2026-10-14 on Xiaomi MiMo v2.6, pro commanders and flash troops, with thinking off
(`ModelParams::disable_thinking`), which the showcase does not set since some models refuse it. One
45-second round spent 59k tokens. Of four matches played with these rules, all four had at least one
subtree collapse, and three had troops dying of old age with their attached children. Whether
interrupts matter varied: in some matches Red never interrupted, in others Red's commander
interrupted every hunter every couple of seconds and Blue scored only with its own (uninterruptible)
cancels. The models also kept trying to cancel the protected commanders, which the rules refuse.

A run with `--rounds 1 --secs 45`, piped, trimmed. Red fills the arena by 19 s, so its own late
spawns fail on the live cap; Blue's two cancels collapse two attached subtrees.

```
  0s  ── round 1 ──
  6s  + red-cmd spawned red-1
  6s  + red-cmd spawned red-2
  6s  + red-cmd spawned red-3
  9s  + red-3 spawned red-4
  9s  + red-3 spawned red-5
 10s  + red-1 spawned red-6
 10s  + red-1 spawned red-7
 11s  + blue-cmd spawned blue-1
 11s  + blue-cmd spawned blue-2
 11s  + red-2 spawned red-8
 11s  ✗ red-2 spawn failed: budget exceeded: live agents limit is 12, spent 13
 18s  ✉ blue-cmd → blue-1: Cancel red-3 immediately - it has 2 attached children (red-4
 ...
 25s  ⚡ blue-1 charging cancel of red-1
 26s  ⚡ blue-cmd charging cancel of red-3
 28s  ✝ red-6 collapsed with red-1
 28s  ✝ red-7 collapsed with red-1
 28s  ✝ red-1 cancelled by blue-1
CORE WAR · round 1/1 · 29s/45s · live 9/12 · tokens 36k/400k
RED 21 (+21 this round)  BLUE 15 (+15 this round)
● red-cmd thinking  “Tree is full at 12 troops - just need to defend against Blue cancels b…”
├─✝ red-1 cancelled by blue-1
│ ├─✝ red-6 collapsed with red-1
│ └─✝ red-7 collapsed with red-1
├─● red-2 thinking  7s left
│ └─● red-8 idle  12s left
└─● red-3 thinking  7s left
  ├─● red-4 idle  10s left
  └─● red-5 idle  10s left
● blue-cmd ⚡ charging cancel of red-3  “Still no kills. Let me fire cancels myself and push the hunters harder…”
├─● blue-1 thinking  12s left
└─● blue-2 thinking  12s left
 29s  ✝ red-4 collapsed with red-3
 29s  ✝ red-5 collapsed with red-3
 29s  ✝ red-3 cancelled by blue-cmd
 36s  ✝ red-8 died with its parent red-2
 36s  ⌛ red-2 died of old age
 37s  + red-cmd spawned red-17
 37s  + red-cmd spawned red-18
 38s  ✗ blue-cmd: the recipient replied with an error: budget exceeded: turns per loop limit is 8, spent 8
 41s  ⌛ blue-2 died of old age
 41s  ⌛ blue-1 died of old age
 45s  bell: red +27, blue +30 this round
CORE WAR · round 1/1 · 45s/45s · live 0/12 · tokens 58k/400k
RED 27 (+27 this round)  BLUE 30 (+30 this round)
✝ red-cmd bell
├─✝ red-17 bell
└─✝ red-18 bell
✝ blue-cmd bell
├─⌛ blue-1 died of old age
└─⌛ blue-2 died of old age

BLUE WINS  red 27 · blue 30 · 58896 tokens
```
