"""Modal sidecar. Tokens come from env, never argv or stdin."""
from __future__ import annotations

import json
import os
import sys


def emit(payload: dict) -> None:
    print(json.dumps(payload, separators=(",", ":")), flush=True)


def fail(message: str) -> None:
    emit({"ok": False, "error": message})
    raise SystemExit(1)


DENY_EXACT = {
    "MODAL_TOKEN_ID",
    "MODAL_TOKEN_SECRET",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_ID",
    "INFISICAL_UNIVERSAL_AUTH_CLIENT_SECRET",
    "INFISICAL_CLIENT_ID",
    "INFISICAL_CLIENT_SECRET",
    "INFISICAL_TOKEN",
    "XATA_ORG_API_KEY",
}

try:
    from allowlist import SECRET_ALLOWLIST
except ImportError:
    SECRET_ALLOWLIST = {
        "WORKOS_API_KEY",
        "WORKOS_CLIENT_ID",
        "WORKOS_WEBHOOK_SECRET",
        "WORKOS_SSO_REDIRECT_URI",
        "WORKOS_SSO_PROVIDERS",
        "SESSION_COOKIE_PASSWORD",
        "INVITATION_TOKEN_HMAC_KEY",
        "SEED_TOKEN_HMAC_KEY",
        "BILLING_DEK_MASTER_KEY",
        "SALESFORCE_OAUTH_STATE_HMAC_KEY",
        "WORKOS_COOKIE_NAME",
        "WORKOS_COOKIE_PASSWORD",
        "NEXT_PUBLIC_WORKOS_REDIRECT_URI",
        "PEPPER_API_URL",
        "NEURA_API_BASE_URL",
        "DEV_LOGIN_EMAIL",
        "DEV_LOGIN_PASSWORD",
        "E2E_TEST_EMAIL",
        "E2E_TEST_PASSWORD",
        "E2E_TEST_ORG_ID",
        "HARNESS_REPO_TOKEN",
        "GITHUB_TOKEN",
        "NPM_TOKEN",
    }


def accepted_from_dict(name: str) -> bool:
    if name in DENY_EXACT or name.startswith("RAILWAY_"):
        return False
    return name == "DATABASE_URL" or name in SECRET_ALLOWLIST


def load_secret_dict() -> dict[str, str]:
    path = os.environ.get("REPOBOX_MODAL_SECRET_FILE")
    if not path:
        return {}
    payload: dict[str, str] = {}
    try:
        with open(path, encoding="utf-8") as handle:
            loaded = json.load(handle)
        if isinstance(loaded, dict):
            payload = {str(key): str(value) for key, value in loaded.items()}
    finally:
        try:
            os.unlink(path)
        except OSError:
            pass
    return {key: value for key, value in payload.items() if accepted_from_dict(key)}


def recover_sandbox_id(request: dict) -> str:
    import modal

    name = request.get("sandbox_name")
    if not isinstance(name, str) or not name:
        fail("terminate requires sandbox_id or sandbox_name")
    errors: list[str] = []
    try:
        for sandbox in modal.Sandbox.list():
            object_id = getattr(sandbox, "object_id", None)
            if object_id and getattr(sandbox, "name", None) == name:
                return object_id
    except Exception as exc:
        errors.append(f"list: {exc}")
    try:
        object_id = modal.Sandbox.from_name("repobox-hosted", name).object_id
        if object_id:
            return object_id
    except Exception as exc:
        errors.append(f"from_name: {exc}")
    detail = "; ".join(errors) if errors else f"sandbox `{name}` was not found"
    fail(f"could not recover sandbox_id for `{name}`: {detail}")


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
            secrets=[modal.Secret.from_dict(load_secret_dict())],
            timeout=int(request.get("timeout_seconds") or 21600),
            idle_timeout=int(request.get("idle_timeout_seconds") or 7200),
            cpu=1, memory=512, name=request.get("sandbox_name"),
            tags={"purpose": "repobox-hosted", "workspace_id": str(request.get("workspace_id") or ""),
                  "host_id": str(request.get("host_id") or ""), "environment": str(request.get("environment") or "")},
        )
        emit({"ok": True, "verb": "create", "sandbox_id": sandbox.object_id, "sandbox_name": request.get("sandbox_name")})
        return
    if verb == "terminate":
        sandbox_id = request.get("sandbox_id")
        if not sandbox_id:
            sandbox_id = recover_sandbox_id(request)
        try:
            modal.Sandbox.from_id(sandbox_id).terminate()
        except Exception as exc:  # noqa: BLE001 - already-gone is success only with a proven id
            message = str(exc).lower()
            if "not found" not in message and "notexist" not in message:
                fail(f"terminate failed: {exc}")
        emit({"ok": True, "verb": "terminate", "sandbox_id": sandbox_id})
        return
    fail(f"unsupported sidecar verb: {verb}")


if __name__ == "__main__":
    main()
