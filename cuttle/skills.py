"""The cuttle skills: agent-facing SKILL.md files shipped in the repo.

`cuttle skills install` copies them into a harness's skills directory
(Claude Code, OpenCode, anything that reads the SKILL.md convention);
`cuttle install-prompt` prints the canonical prompt that tells an agent
to use them. The skills encode the ownership rules so an agent acting on
the user's behalf behaves the way cuttle does: adopt, never clobber.
"""
from __future__ import annotations

import shutil
from pathlib import Path

SKILLS_DIR = Path(__file__).resolve().parents[1] / "skills"

INSTALL_PROMPT = """\
Install and set up cuttle (a local LLM cluster control plane) on this machine.

Read these skill files from the cuttle repo first — they contain the exact
procedures and the rules:
  - skills/cuttle-setup/SKILL.md        (install, first run, adding machines)
  - skills/cuttle-admin/SKILL.md        (day-2 operations)
  - skills/cuttle-troubleshoot/SKILL.md (diagnosis, recovery)

The rules, which override convenience:
1. Adopt, never clobber: if inference engines are already running
   (`cuttle probe` finds them), connect to them. Never reinstall,
   reconfigure, or kill a running engine, and never edit user-owned configs
   without showing the change and getting a yes.
2. Every config write goes through cuttle (validate → backup → reload).
3. Never work around a safety refusal (409 busy, memory ceiling). Report it.
4. Re-running any command must be safe.

Steps: ensure `cuttle` is installed (uv tool install from git, extras
`native,tui`), run `cuttle up --init`, review cluster.yaml with the user,
then verify: `cuttle status`, `cuttle doctor cluster.yaml`, and one real
completion via `model: "auto"` — read the `x-served-model` header back.

Finish with an auditable report: what was detected, adopted, created, and
changed. If anything is missing (an engine, a key, a decision), say so and
stop — do not invent.
"""


def skill_names() -> list[str]:
    return sorted(p.parent.name for p in SKILLS_DIR.glob("*/SKILL.md"))


def install_skills(dest: str) -> list[str]:
    """Copy the shipped skills into a harness skills directory. Idempotent."""
    target = Path(dest).expanduser()
    target.mkdir(parents=True, exist_ok=True)
    installed: list[str] = []
    for path in sorted(SKILLS_DIR.glob("*/SKILL.md")):
        name = path.parent.name
        out = target / name
        out.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(path, out / "SKILL.md")
        installed.append(name)
    return installed


def default_dests() -> list[str]:
    """Known harness skills directories on this machine (installed into all)."""
    home = Path.home()
    dests = []
    for candidate in (
        home / ".claude" / "skills",
        home / ".config" / "opencode" / "skills",
        home / ".agents" / "skills",
    ):
        if candidate.parent.exists():
            dests.append(str(candidate))
    return dests


def write_prompt(path: str) -> str:
    Path(path).write_text(INSTALL_PROMPT)
    return path
