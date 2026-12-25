"""examples/fs/virt.py turns a run's stop reason into its message and exit status.

#199: HelmSystem.run()/run_jit() report a guest exit as "exit:<code>"
(runtime/helm-python/src/system/mod.rs), but virt.py compared the stop reason
with the bare string "exit". A clean guest poweroff therefore printed
"[fs] stopped: exit:0" and the process exited with status 1, so every script
that judges a run by helm's exit status (the lmbench comparison, #195) saw a
failure.
"""

import importlib.util
import sys
import types
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "examples" / "fs" / "virt.py"


@pytest.fixture(scope="module")
def virt():
    # virt.py refuses to load outside the helm launcher and imports the native
    # extension at module level; stand in for both.
    saved_launcher = getattr(sys, "_helm_launcher", None)
    saved_ng = sys.modules.get("_helm_ng")
    sys._helm_launcher = "helm-system-aarch64"
    sys.modules["_helm_ng"] = types.ModuleType("_helm_ng")
    sys.path.insert(0, str(ROOT / "python"))
    try:
        spec = importlib.util.spec_from_file_location("virt_under_test", SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        yield module
    finally:
        sys.path.remove(str(ROOT / "python"))
        if saved_ng is None:
            sys.modules.pop("_helm_ng", None)
        else:
            sys.modules["_helm_ng"] = saved_ng
        if saved_launcher is None:
            del sys._helm_launcher
        else:
            sys._helm_launcher = saved_launcher


def test_a_guest_exit_reported_as_exit_code_is_an_exit_with_that_status(virt):
    assert virt._stop_outcome("exit:0", 0) == ("exit", 0)
    assert virt._stop_outcome("exit:3", 3) == ("exit", 3)


def test_the_bare_exit_reason_is_still_an_exit(virt):
    assert virt._stop_outcome("exit", 0) == ("exit", 0)


def test_other_stop_reasons_keep_their_meaning(virt):
    # The neighbours of the fix: these must not turn into exits.
    assert virt._stop_outcome("quantum", 0) == ("limit", None)
    assert virt._stop_outcome("interrupt", 0) == ("interrupt", 130)
    assert virt._stop_outcome("breakpoint", 0) == ("stopped", 1)
    assert virt._stop_outcome("exited-early", 0) == ("stopped", 1)
