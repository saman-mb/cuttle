"""Skills library: install the agent-facing cuttle skills."""
import pytest

from cuttle.skills import INSTALL_PROMPT, install_skills, skill_names


def test_three_skills_ship():
    names = skill_names()
    assert "cuttle-setup" in names
    assert "cuttle-admin" in names
    assert "cuttle-troubleshoot" in names
    assert len(names) == 3


def test_install_skills_copies_into_dest(tmp_path):
    dest = tmp_path / "skills"
    installed = install_skills(dest=str(dest))
    assert set(installed) == set(skill_names())
    for name in skill_names():
        assert (dest / name / "SKILL.md").exists()
        text = (dest / name / "SKILL.md").read_text()
        assert "cuttle" in text.lower()


def test_install_skills_is_idempotent(tmp_path):
    dest = tmp_path / "skills"
    install_skills(dest=str(dest))
    again = install_skills(dest=str(dest))
    assert set(again) == set(skill_names())


def test_install_prompt_carries_the_rules():
    prompt = INSTALL_PROMPT
    assert "cuttle" in prompt
    assert "never" in prompt.lower() or "do not" in prompt.lower()
    assert "skills/cuttle" in prompt  # references the skill files
    assert "report" in prompt.lower()  # auditable summary requirement


def test_install_prompt_names_the_verification(tmp_path):
    from cuttle.skills import write_prompt

    path = write_prompt(str(tmp_path / "install-prompt.md"))
    text = open(path).read()
    assert "cuttle status" in text and "x-served-model" in text
