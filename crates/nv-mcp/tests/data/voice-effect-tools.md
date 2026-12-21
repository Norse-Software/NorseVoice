# MCP tools for voice effects

These tools are hidden until `config.toml` switches voice effects on, so `docs/mcp.md` does not list
them. `crates/nv-mcp/tests/mcp.rs` checks that the tables match the tools. When voice effects are on
for everyone, move the tables to `docs/mcp.md`.

## Live effects

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `voice_fx_get` | `channel?` | active | Reads the effect of each mixer channel: `on`, `effect`, `name`, `amount` (0-100, 50 is the effect's own setting) and `amount_label`, every value in `params`, `latency_ms`, `fault`, `podmic`, plus `available` (the safety fuse), `unavailable_because`, `on_fault` and `allow_assistant_live` ("Allow the assistant to change voice effects live"). Starts nothing (read-only) |
| `voice_fx_list` | `–` | active | The ready-made effects and the ones the person saved (`id`, `name`, `description`, `builtin`, `amount_label`, `uses_pitch`, values at amount 50) and every parameter (`id`, `key`, `group`, `unit`, `min`, `max`, `step`, `default`) (read-only) |
| `voice_fx_set` | `channel?`, `effect?`, `amount?` (0-100), `params?` (object of numbers by id or key), `on?` | active | Chooses an effect, sets the amount or single values (`params` makes the effect `custom`) and/or switches it on or off; without `channel` it applies to every channel. At least one of `effect`, `amount`, `params`, `on` is needed. Limits below. One undo step labeled "Assistant" (`step_id` in the answer; `mixer_undo` takes it back) |
| `voice_fx_off` | `channel?` | active | Switches the effect off on one channel or on all. **Always allowed**: also during a recording, while Norse Voice Mix is on and after a fault; not counted by the rate limit. The chosen effect and its values are kept. One undo step |
| `voice_fx_save_preset` | `id`, `name`, `channel?`, `params?` | active | Saves a custom effect as a **new** file (`voice-effects/<id>.toml`) from `params` and/or from the effect on `channel` now. An id that exists is refused (replacing needs the person in the app); a ready-made id is refused. Counts as one write |

## A voice effect on a finished take

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `voice_fx_apply` | `take`, `effect`, `amount?` (0–100), `tracks?`, `voice_settings?` (`true` \| `false`), `use_version?` (`true` \| `false`) | active | Applies a voice effect to a finished take, as a new version of each voice track and of the mix: `<take>/voice-fx/<track>.voice-fx.wav`, listed in `<take>/versions.toml`. Returns the job (counts as one write) |
