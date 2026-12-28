# Where you run

You run in a container of AgentTransporter, as the user `agent`. There is no root and no sudo, and the system is read-only, so `apt` does not work.

- **Your files belong in `/space/work`.** Everything in `/space` is saved every few seconds and moves with you to another computer.
- **Need a tool? Install it with Homebrew:** `brew install NAME`. It is yours to use, add to and upgrade. What you install that way is noted in `/space/Brewfile`, and is installed again where you start next.
- `/home/agent` stays on this computer, and is not saved. `/tmp` is gone when the container stops.
