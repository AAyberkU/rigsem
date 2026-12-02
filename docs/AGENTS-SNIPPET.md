# Snippet for AGENTS.md / CLAUDE.md / .cursorrules

Paste the block below into the instruction file of an agent that does not use the Claude Code
plugin (Codex, Cursor, Kilo, OpenCode, ...). It assumes `rigsem` is on `PATH`
(see [INSTALL.md](../INSTALL.md)).

````markdown
## Heavy jobs: use rigsem

This PC is shared by several agents. Run heavy commands through `rigsem run` so they queue for
CPU, RAM and VRAM instead of freezing the machine.

- Heavy means minutes or gigabytes: builds, test suites, local AI models, renders, video
  encodes, game exports. Quick commands (`git`, `ls`, `rg`) run directly.
- Prefix the command: `rigsem run -- cargo build --release`. rigsem exits with the job's exit
  code and passes its output through. Its own lines start with `rigsem:` (stderr).
- On the first run of a job, give an estimate:
  `rigsem run --ram 8G --vram 6G --cpu 8 --gpu heavy -- python train.py`.
  After that rigsem uses the measured numbers. `--gpu heavy` is for jobs that keep the GPU busy.
- If the same job runs with changing arguments, add a fixed name: `--kind video-encode`.
- `rigsem: queued ...` means the PC is busy. Wait. Never kill, retry or re-submit a queued job.
  rigsem never kills a job unless you ask for a limit: it stops a job that runs past a
  `--max-time` you set (exit 124), or on Windows one that passes a runaway limit the user set in
  the config (exit 125). Use `--max-time` only for commands that may hang. A `warning` line is
  information only.
- A job may wait or run longer than your tool timeout (often 10 minutes). Start long jobs in the
  background and poll their output.
- Windows: job windows open minimised and unfocused by default. Pass `--focus` when the window
  must be visible or focused: showing an app or game to the user, a headed browser or game that
  must render on screen for screenshots or tests, anything that relies on being the foreground
  window. Minimised windows may not render (browsers throttle hidden windows).
- `rigsem status` shows what runs and waits. `rigsem plan -- <cmd>` shows what a run would
  reserve. `rigsem history` shows what kinds of jobs were measured.
````
