# CliTalkAgent headless browser guard.
#
# The backend writes this file to <data_dir>/headless-guard/sitecustomize.py and puts that
# directory first on PYTHONPATH for every resident agent it spawns. Python imports
# `sitecustomize` at startup, so every Python script an agent runs loads this guard.
#
# The agents run on the owner's work computer. Every Playwright browser they start runs in
# the background: launch() and launch_persistent_context() always get headless=True. For
# Chromium without an explicit channel or executable, the guard also selects
# channel="chromium" (the new headless mode), hides the automation flag, and gives contexts
# without their own user agent the desktop Chrome one. Sites that block the old headless
# shell (for example airline booking pages) then still load.
#
# The patch is applied lazily when Playwright's browser_type module is imported, so scripts
# that do not use Playwright pay nothing.

import importlib.abc
import importlib.machinery
import sys

_TARGET = "playwright._impl._browser_type"


_HIDE_AUTOMATION_ARG = "--disable-blink-features=AutomationControlled"


def _is_chromium(browser_type):
    try:
        return browser_type.name == "chromium"
    except Exception:
        return False


def _force_background(browser_type, kwargs):
    kwargs["headless"] = True
    if not _is_chromium(browser_type):
        return
    if not kwargs.get("channel") and not kwargs.get("executablePath"):
        kwargs["channel"] = "chromium"
    args = list(kwargs.get("args") or [])
    if _HIDE_AUTOMATION_ARG not in args:
        args.append(_HIDE_AUTOMATION_ARG)
    kwargs["args"] = args


def _desktop_user_agent(version):
    major = str(version or "").split(".")[0] or "146"
    return (
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
        f"(KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )


def _use_desktop_user_agent(browser):
    # Headless Chromium reports "HeadlessChrome" in its user agent. Contexts that do not set
    # their own user agent get the desktop Chrome one; new_page() creates its context through
    # new_context(), so both paths are covered.
    original_new_context = browser.new_context
    user_agent = _desktop_user_agent(browser.version)

    async def new_context(*args, **kwargs):
        if not kwargs.get("userAgent"):
            kwargs["userAgent"] = user_agent
        return await original_new_context(*args, **kwargs)

    browser.new_context = new_context


def _patch(module):
    browser_type = getattr(module, "BrowserType", None)
    if browser_type is None or getattr(browser_type, "_clitalk_headless_guard", False):
        return
    original_launch = browser_type.launch
    original_persistent = browser_type.launch_persistent_context

    async def launch(self, *args, **kwargs):
        _force_background(self, kwargs)
        browser = await original_launch(self, *args, **kwargs)
        if _is_chromium(self):
            try:
                _use_desktop_user_agent(browser)
            except Exception:
                pass
        return browser

    async def launch_persistent_context(self, *args, **kwargs):
        _force_background(self, kwargs)
        return await original_persistent(self, *args, **kwargs)

    browser_type.launch = launch
    browser_type.launch_persistent_context = launch_persistent_context
    browser_type._clitalk_headless_guard = True


class _GuardLoader(importlib.abc.Loader):
    def __init__(self, inner):
        self._inner = inner

    def create_module(self, spec):
        return self._inner.create_module(spec)

    def exec_module(self, module):
        self._inner.exec_module(module)
        try:
            _patch(module)
        except Exception:
            pass


class _GuardFinder(importlib.abc.MetaPathFinder):
    def find_spec(self, fullname, path, target=None):  # noqa: ARG002 (MetaPathFinder signature)
        if fullname != _TARGET:
            return None
        spec = importlib.machinery.PathFinder.find_spec(fullname, path)
        if spec is None or spec.loader is None:
            return spec
        spec.loader = _GuardLoader(spec.loader)
        return spec


if not any(isinstance(finder, _GuardFinder) for finder in sys.meta_path):
    sys.meta_path.insert(0, _GuardFinder())
