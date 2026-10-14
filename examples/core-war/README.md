# core-war

Two teams of agents fight over one runtime. Red scores while its troops stay alive, Blue scores by
cancelling them, and every agent's tools are runtime operations (`spawn`, `ps`, `cancel`,
`interrupt`, `whisper`), so the game board is the harness's process tree and the rules are its
cancellation guarantees.

## What makes it work

- `Cx::spawn` with `outlive_call()` or `detached()`: an attached troop dies with its parent, a
  detached one survives it. Cancelling a Red parent collapses its whole attached subtree in one
  call; the screen shows the cause of each death from `AgentFinished::cancel_cause`
  (`Cancelled` vs `ParentFinished`).
- `Cx::cancel(id)` and `Cx::interrupt(id)`: a Blue cancel charges for 3 s inside the tool chain,
  and a Red interrupt during the charge cancels that tool call without killing the hunter. An
  interrupt also cuts a hunter's model call short, so it forgets the order it was acting on.
- `RuleBook`, one `Middleware<ToolCall>` on the `Harness`: no friendly fire, commanders are
  protected, Red cannot cancel, Blue cancels charge, at most 3 live children per agent, and Red
  pays for every spawn that succeeds. `RuntimeConfig::max_tool_concurrency` of 1 runs each
  agent's tool calls one at a time, so a reply with several spawns cannot slip past the fan-out
  and an agent charges one cancel at a time.
- `harness_middleware::Budget` on the spawn and model chains: a hard cap of 12 live agents shared
  by both teams (filling the arena starves the enemy), trees at most three troops deep below a
  commander, and a 400k-token budget for the match. The agents are told all three.
- `Harness::mailbox` / `Cx::mailbox`: each agent's id is reserved and registered with the referee
  before it is spawned, and a troop's orders are sent into its mailbox before it exists.
- `harness_policies::Service` with `delivery_content`: every agent sleeps on its inbox; orders and
  whispers wake it, labelled with their real sender. Old age is `Endpoint::close` plus
  `interrupt`, so the troop finishes and its attached children die with `ParentFinished`.
- `Harness::subscribe`: the referee's tree and its activity column come from the event stream.
  The same tree, uncolored, is what the agents get from `ps`.

## Run it

```sh
HARNESS_MODEL=<commander model> HARNESS_FAST_MODEL=<troop model> \
  cargo run -p core-war -- [--rounds 2] [--secs 60]
```

Credentials and endpoint come from `ANTHROPIC_API_KEY` (or `ANTHROPIC_AUTH_TOKEN`) and
`ANTHROPIC_BASE_URL`. Thinking is off for every agent so a turn fits in a 60-second round. In a
terminal the screen redraws once a second; piped, it prints the log as it happens and the tree
every ten seconds. A default match on MiMo (pro commanders, flash troops) spends 150k to 230k
tokens. `cargo test -p core-war` plays scripted rounds offline.

Of four matches played with these rules, all four had at least one subtree collapse and three
had troops dying of old age with their attached children. Whether interrupts matter varies: in some matches Red never interrupts, in
others Red's commander interrupts every hunter every couple of seconds and Blue scores only
with its own (uninterruptible) cancels. Models also keep trying to cancel the protected
commanders, which the rules refuse.

## A run

A default match on MiMo, trimmed:

```
 25s  ⚡ blue-3 charging cancel of red-1
 26s  ✋ red-cmd interrupted blue-3
 26s  ⚡ blue-3's charge at red-1 aborted
 ...
 35s  ✝ red-3 died with its parent red-1
 35s  ✝ red-4 died with its parent red-1
 35s  ✝ red-6 died with its parent red-2
 35s  ⌛ red-1 died of old age
 35s  ✝ red-7 died with its parent red-2
 35s  ⌛ red-2 died of old age
 ...
 52s  ⚡ blue-cmd charging cancel of red-9
 52s  + red-9 spawned red-14
 52s  ✗ red-9 spawn refused: at the fan-out limit of 3 live children
 55s  ✝ red-11 collapsed with red-9
 55s  ✝ red-10 collapsed with red-9
 55s  ✝ red-14 collapsed with red-9
 55s  ✝ red-9 cancelled by blue-cmd
 60s  bell: red +38, blue +20 this round
  0s  ── round 2 ──
 ...
 19s  + red-cmd spawned red-19 ◇
 24s  + red-19 spawned red-20
 24s  + red-19 spawned red-21
 38s  + red-21 spawned red-22
 38s  + red-21 spawned red-23
 39s  + red-20 spawned red-24
 43s  ⚡ blue-11 charging cancel of red-19
 43s  + red-20 spawned red-25
 46s  ✝ red-25 collapsed with red-19
 46s  ✝ red-24 collapsed with red-19
 46s  ✝ red-22 collapsed with red-19
 46s  ✝ red-20 collapsed with red-19
 46s  ✝ red-23 collapsed with red-19
 46s  ✝ red-21 collapsed with red-19
 46s  ✝ red-19 cancelled by blue-11
 ...
 60s  bell: red +21, blue +55 this round
CORE WAR · round 2/2 · 60s/60s · live 0/12 · tokens 231k/400k
RED 59 (+21 this round)  BLUE 75 (+55 this round)
✝ red-cmd bell
├─✝ red-28 bell
│ ├─✝ red-30 bell
│ └─✝ red-31 bell
└─✝ red-29 bell
  └─✝ red-32 bell
✝ blue-cmd bell
├─✝ blue-9 bell
├─✝ blue-10 bell
└─✝ blue-11 bell

BLUE WINS  red 59 · blue 75 · 231659 tokens
```
