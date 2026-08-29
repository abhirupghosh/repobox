"""Certified Modal image bake. Frozen before Sandbox.create. Never bake secrets."""

from __future__ import annotations

from pathlib import Path

PG_MAJOR = "18"

IGNORE_PATTERNS = [
    ".git",
    ".git/**",
    "**/.git/**",
    ".venv",
    ".venv/**",
    "**/node_modules/**",
    "**/.next/**",
    "**/dist/**",
    "**/.turbo/**",
    "**/.pytest_cache/**",
    "**/.mypy_cache/**",
    "**/.ruff_cache/**",
    "**/__pycache__/**",
    ".claude/**",
    "docs/prototypes/**",
    "thoughts/**",
    "**/.modal-neura-sandbox*.json",
    "**/.env",
    "**/.env.*",
    "**/.netrc",
    "**/.pgpass",
    "**/.git-credentials",
    "**/.aws/credentials",
    "**/.aws/config",
    "**/.ssh/**",
    "**/.docker/config.json",
    "**/credentials.json",
    "**/.npmrc",
]

GATE_SQL_FILENAMES = ("sandbox_rls_gate.sql", "sandbox_tenant_probe.sql")

APT_PACKAGES = (
    "bash",
    "build-essential",
    "ca-certificates",
    "curl",
    "git",
    "gnupg",
    "lsb-release",
    "nginx",
    "openssl",
    "redis-server",
    "sed",
    "procps",
    "unzip",
    "libmagic1",
)

START_SCRIPT = "scripts/modal_neura_start.sh"


def start_script(repo_root: Path) -> Path:
    return repo_root / START_SCRIPT


def gate_sql_files(repo_root: Path, stack: str) -> list[tuple[Path, str]]:
    if stack != "full":
        return []
    return [(repo_root / "scripts" / name, f"/workspace/{name}") for name in GATE_SQL_FILENAMES]


def build_image(modal, repo_root: Path, frontend_root: Path, db_mode: str, stack: str = "full"):
    """Assemble the immutable image object. Do not mutate it after Sandbox.create."""
    image = modal.Image.debian_slim(python_version="3.12").apt_install(*APT_PACKAGES)
    if db_mode != "xata":
        image = image.run_commands(
            "install -d /usr/share/postgresql-common/pgdg",
            "curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc "
            "-o /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc",
            'echo "deb [signed-by=/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc] '
            'https://apt.postgresql.org/pub/repos/apt $(lsb_release -cs)-pgdg main" '
            "> /etc/apt/sources.list.d/pgdg.list",
            "apt-get update",
            f"apt-get install -y postgresql-{PG_MAJOR} postgresql-contrib-{PG_MAJOR} "
            f"postgresql-{PG_MAJOR}-pgvector",
            f"test -f /usr/share/postgresql/{PG_MAJOR}/extension/vector.control",
        ).env({"NEURA_PG_MAJOR": PG_MAJOR})
    image = (
        image.run_commands(
            "curl -fsSL https://dl.min.io/server/minio/release/linux-amd64/minio "
            "-o /usr/local/bin/minio && chmod +x /usr/local/bin/minio",
            "curl -fsSL https://dl.min.io/client/mc/release/linux-amd64/mc "
            "-o /usr/local/bin/mc && chmod +x /usr/local/bin/mc",
        )
        .run_commands(
            "curl -fsSL https://temporal.download/cli.sh | sh",
            "ln -sf /root/.temporalio/bin/temporal /usr/local/bin/temporal",
            "temporal --version",
        )
        .run_commands(
            "curl -fsSL https://deb.nodesource.com/setup_22.x | bash -",
            "apt-get install -y nodejs",
            "npm install -g pnpm@11",
            "curl -fsSL https://bun.sh/install | bash",
            "ln -sf /root/.bun/bin/bun /usr/local/bin/bun",
            "ln -sf /root/.bun/bin/bunx /usr/local/bin/bunx",
            "bun --version",
            "curl -LsSf https://astral.sh/uv/install.sh | sh",
            "ln -sf /root/.local/bin/uv /usr/local/bin/uv",
        )
        .add_local_dir(repo_root, "/workspace/platform", ignore=IGNORE_PATTERNS)
        .add_local_dir(frontend_root, "/workspace/neura-frontend", ignore=IGNORE_PATTERNS)
        .add_local_file(start_script(repo_root), "/workspace/start.sh")
    )
    frontend_npmrc = frontend_root / ".npmrc"
    if frontend_npmrc.is_file():
        image = image.add_local_file(
            frontend_npmrc, "/workspace/neura-frontend/.npmrc"
        )
    for host_path, image_path in gate_sql_files(repo_root, stack):
        image = image.add_local_file(host_path, image_path)
    return image
