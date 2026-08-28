"""Modal sidecar. Tokens come from env, never argv or stdin."""
from __future__ import annotations

import json
import sys


def emit(payload: dict) -> None:
    print(json.dumps(payload, separators=(",", ":")), flush=True)


def fail(message: str) -> None:
    emit({"ok": False, "error": message})
    raise SystemExit(1)


def recover_sandbox_id(request: dict) -> str | None:
    import modal

    name = request.get("sandbox_name")
    if not isinstance(name, str) or not name:
        return None
    try:
        for sandbox in modal.Sandbox.list():
            if getattr(sandbox, "name", None) == name:
                return sandbox.object_id
    except Exception:
        pass
    try:
        return modal.Sandbox.from_name("repobox-hosted", name).object_id
    except Exception:
        return None


def main() -> None:
    if len(sys.argv) < 2:
        fail("sidecar verb required")
    verb = sys.argv[1]
    try:
        request = json.load(sys.stdin)
    except json.JSONDecodeError as exc:
        fail(f"invalid sidecar request: {exc}")
    if verb == "reserve":
        emit({"ok": True, "verb": "reserve", "launch_id": request.get("launch_id"), "sandbox_name": request.get("sandbox_name")})
        return
    try:
        import modal
    except ImportError as exc:
        fail(f"modal sdk unavailable: {exc}")
    if verb == "create":
        sandbox = modal.Sandbox.create(
            "bash", "-c", "exec sleep infinity",
            app=modal.App.lookup("repobox-hosted", create_if_missing=True),
            image=modal.Image.debian_slim(python_version="3.12"),
            secrets=[modal.Secret.from_dict({})],
            timeout=int(request.get("timeout_seconds") or 21600),
            idle_timeout=int(request.get("idle_timeout_seconds") or 7200),
            cpu=1, memory=512, name=request.get("sandbox_name"),
            tags={"purpose": "repobox-hosted", "workspace_id": str(request.get("workspace_id") or ""),
                  "host_id": str(request.get("host_id") or ""), "environment": str(request.get("environment") or "")},
        )
        emit({"ok": True, "verb": "create", "sandbox_id": sandbox.object_id, "sandbox_name": request.get("sandbox_name")})
        return
    if verb == "terminate":
        sandbox_id = request.get("sandbox_id") or recover_sandbox_id(request)
        if not sandbox_id:
            emit({"ok": True, "verb": "terminate", "sandbox_id": None})
            return
        try:
            modal.Sandbox.from_id(sandbox_id).terminate()
        except Exception as exc:  # noqa: BLE001 - already-gone is success
            message = str(exc).lower()
            if "not found" not in message and "notexist" not in message:
                fail(f"terminate failed: {exc}")
        emit({"ok": True, "verb": "terminate", "sandbox_id": sandbox_id})
        return
    fail(f"unsupported sidecar verb: {verb}")


if __name__ == "__main__":
    main()
