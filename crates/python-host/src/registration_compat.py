"""Temporary registration boundary and session-local replay ownership.

Remove this unit and its bootstrap together when the native SDK replaces it.
Replay uses the host's real registrars, but never publishes a second activation.
"""
import re

_REGISTRAR_NAME = re.compile(r"register_[a-z0-9_]{1,48}")
# The boundary's most recent refusal with a validated registrar name: (the exception it raised,
# an exact-str registrar name). The host-generated note names a registrar only for that very exception
# object, so an exception that a plugin builds never causes a note. A plugin runs with the host's
# privilege and can write this module state, so the note is not a security boundary.
_refused = None
_UNSUPPORTED_REGISTRATIONS = {
    "register_model_provider": "model_provider",
    "register_model": "model_provider",
    "register_terminal_provider": "terminal_provider",
    "register_terminal": "terminal_provider",
    "register_browser_provider": "browser_provider",
    "register_browser": "browser_provider",
    "register_secret_provider": "secret_store",
    "register_secrets": "secret_store",
    "register_cron_provider": "cron",
    "register_delegation_provider": "delegation",
    "register_desktop": "desktop",
    "register_desktop_pane": "desktop",
}


class RegistrationBoundary:
    """Real registrar methods win normal lookup; a missing method never promises support."""

    def __getattr__(self, name):
        global _refused
        error = AttributeError(f"PluginHost.{name} is unavailable")
        if name.startswith("register_"):
            class_name = _UNSUPPORTED_REGISTRATIONS.get(name)
            self._unsupported.add(f"class:{class_name}" if class_name is not None else name)
            match = _REGISTRAR_NAME.fullmatch(name)
            if match:
                _refused = (error, match.group(0))
        raise error


def unsupported_registrar_note(exc):
    """Name the registrar only for the boundary's last recorded exception; nothing for any other."""
    refused = _refused
    if refused is not None and exc is refused[0]:
        return f" (unsupported registrar {refused[1]})"
    return ""


class ProviderReplay:
    """Own real, unpublished registrations for one provider's session.

    A replay handle can be inspected or disposed without changing the activation
    that serves process-level callbacks. Session shutdown retires these handles;
    replay unload callbacks are registrations only, never a second plugin unload.
    """

    def __init__(self, host):
        self._context = type(host)(host.plugin_id, host._compat, None, host._host_version)
        self.plugin_id = host.plugin_id
        self.get_config = host.get_config
        self.contract = self._context.contract
        if hasattr(host, "llm"):
            self.llm = host.llm

    @property
    def provider(self):
        return self._context._provider

    def __getattr__(self, name):
        if name.startswith("register_") or name == "on_unload":
            return getattr(self._context, name)
        raise AttributeError(name)

    def close(self):
        context = self._context
        if context._closed:
            return
        context._closed = True
        errors = []
        for registration in reversed(context._registrations):
            try:
                registration.dispose()
            except Exception as exc:
                errors.append(type(exc).__name__)
        context._registrations.clear()
        if errors:
            raise RuntimeError("Replay registration cleanup failed: " + ", ".join(errors))
