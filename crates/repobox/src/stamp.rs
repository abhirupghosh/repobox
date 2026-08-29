//! Provider-independent branch identity checks backed by the managed backend's
//! locked asyncpg environment.  The runner is intentionally a small boundary:
//! it never accepts an interpreter path, helper module, or libpq command.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use repobox_core::identity::validate_environment_name;
use repobox_core::redaction::SecretRedactor;
use repobox_core::workspace::{
    StampRunnerConfig, WORKSPACE_FILE_NAME, WorkspaceConfig, discover as discover_workspace,
};
use repobox_core::{ErrorKind, RepoboxError, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use url::Url;
use uuid::Uuid;

use crate::environment::OperationCancellation;

const RUNNER_TIMEOUT: Duration = Duration::from_secs(45);
const RUNNER_OUTPUT_LIMIT: usize = 64 * 1024;
const RUNNER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

pub trait StampRunner: Send + Sync {
    fn write<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn verify<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn runtime_role<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        role: &'a str,
        password: &'a str,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<Url>> + Send + 'a>>;

    /// Read the one non-secret identity row used to decide whether an
    /// enumerated branch is eligible for pruning. Implementations which do
    /// not support inspection fail closed by default.
    fn inspect<'a>(
        &'a self,
        _repository: &'a Path,
        _direct_url: &'a Url,
        _cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<StampIdentity>> + Send + 'a>> {
        Box::pin(async {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "identity_stamp_inspection_unavailable",
                "the identity-stamp runner cannot inspect this branch",
            )
            .with_suggestion(
                "Do not prune the branch automatically; inspect its identity manually.",
            ))
        })
    }
}

pub struct ManagedStampRunner;

pub static MANAGED_STAMP_RUNNER: ManagedStampRunner = ManagedStampRunner;

impl StampRunner for ManagedStampRunner {
    fn write<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(write_stamp(repository, direct_url, request, cancellation))
    }

    fn verify<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(verify_stamp(repository, direct_url, request, cancellation))
    }

    fn runtime_role<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        request: &'a StampRequest,
        role: &'a str,
        password: &'a str,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<Url>> + Send + 'a>> {
        Box::pin(provision_runtime_role(
            repository,
            direct_url,
            request,
            role,
            password,
            cancellation,
        ))
    }

    fn inspect<'a>(
        &'a self,
        repository: &'a Path,
        direct_url: &'a Url,
        cancellation: &'a OperationCancellation,
    ) -> Pin<Box<dyn Future<Output = Result<StampIdentity>> + Send + 'a>> {
        Box::pin(inspect_stamp(repository, direct_url, cancellation))
    }
}

// Values arrive only through the explicit child environment.  This fixed
// program is deliberately supplied on stdin so the argv remains exactly the
// locked uv invocation below.
const ASYNCPG_PROGRAM: &str = r#"
import asyncio
import json
import os
import asyncpg
from pathlib import Path

origin = getattr(asyncpg, '__file__', None)
if origin is None or not any(part in {'site-packages', 'dist-packages'} for part in Path(origin).resolve().parts):
    raise RuntimeError('asyncpg did not load from the locked uv environment')

ROLE_QUERY = '''
SELECT rolsuper, rolbypassrls, rolcreaterole, rolcreatedb,
       rolreplication, rolcanlogin
FROM pg_roles WHERE rolname = $1
'''

# What the role can ACQUIRE, not merely what it can exercise as-is.
#
# has_table_privilege alone answers the second question: it folds in PUBLIC and
# inherited membership, which a direct REVOKE cannot see. It does not see a
# membership granted WITH INHERIT FALSE, SET TRUE -- that confers nothing until
# the session runs SET ROLE, one statement away, after which the role writes the
# stamp freely. So `settable` asks the same privilege question of every role
# reachable by SET ROLE.
#
# Reachability is 'SET', not 'MEMBER'. PG16 split membership into independent
# INHERIT and SET options, and 'MEMBER' reports the membership while ignoring
# whether it can be assumed -- so a WITH SET FALSE grant, which SET ROLE refuses,
# would be reported as write access and refuse a handoff over a path that does
# not exist. 'SET' honours the option at every hop, including chains. Servers
# before 16 reject the mode outright and fall back to 'MEMBER', which over-
# refuses there rather than under-refusing.
#
# Attribution comes from the table's own ACL, never from probing
# has_table_privilege per candidate role. That probe answers whether a role has
# access, not why, and a grant to PUBLIC makes it true for every role on the
# server -- so probing would blame an innocent membership for access the runtime
# role already holds directly, and send the operator to revoke it. The ACL says
# which grantee actually carries the privilege.
#
# It also settles what PUBLIC means. `PUBLIC` in a GRANT is a pseudo-grantee with
# OID 0, but `"PUBLIC"` is also a legal role name, and the two render as the same
# string. The OID separates them, so `public_grant` is reported on its own and
# every name in `grantees` is a real role that gets quoted.
#
# Some authority carries no ACL entry at all. A superuser writes every table,
# and a member of the predefined pg_write_all_data role writes every table's
# rows -- verified live: both forge the stamp through SET ROLE with zero ACL
# entries and no ownership. Those are checked as role properties, since there is
# nothing in the ACL to read. pg_write_all_data does not confer TRUNCATE, also
# verified, so it is asked per privilege rather than as a blanket. It does not
# exist before PostgreSQL 14, where the OID lookup yields NULL and the whole
# test is NULL, which `IS TRUE` reads as false.
#
# Write access can also be granted one column at a time. has_table_privilege
# reports false for a column-only grant, so the row could be rewritten with the
# check seeing nothing -- verified. has_any_column_privilege covers it, and only
# INSERT and UPDATE have a column form; asking it for DELETE or TRUNCATE is an
# error rather than a false. Column grants live in pg_attribute.attacl, so the
# ACL used for attribution is the union of both catalogs. A table-level REVOKE
# clears a column grant, also verified, so the remedy needs no column form.
#
# A NULL relacl means owner-default privileges and no explicit grants at all;
# aclexplode yields nothing for it, which is the right answer, because ownership
# is reported separately.
#
# The attribution columns exist so the refusal can name the statement that
# actually clears the finding. `grantees` is who holds a table grant, while
# `revoke_membership` is the role's *direct* membership to drop -- in a chain the
# holder is not a role the runtime role is directly a member of, so revoking the
# holder would be a no-op.
WRITE_PRIVILEGE_QUERY = '''
WITH acquire AS (
    SELECT CASE WHEN current_setting('server_version_num')::int >= 160000
                THEN 'SET' ELSE 'MEMBER' END AS mode
),
target AS (
    SELECT c.oid AS oid, c.relowner AS relowner, c.relacl AS relacl
    FROM pg_class c WHERE c.oid = 'public._repobox_identity'::regclass
),
acl AS (
    SELECT a.privilege_type AS privilege, a.grantee AS grantee
    FROM target t, aclexplode(t.relacl) a
    UNION
    SELECT a.privilege_type AS privilege, a.grantee AS grantee
    FROM target t
    JOIN pg_attribute att ON att.attrelid = t.oid AND att.attnum > 0 AND NOT att.attisdropped
    CROSS JOIN LATERAL aclexplode(att.attacl) a
),
wanted AS (
    SELECT unnest(ARRAY['INSERT', 'UPDATE', 'DELETE', 'TRUNCATE']) AS privilege
),
-- Every principal that can write, by any source, with one definition of
-- "can reach" used throughout. Splitting these into separate predicates is how
-- a source ends up asking a different reachability question from its neighbour.
writers AS (
    SELECT p.privilege AS privilege, r.oid AS oid, r.rolname AS rolname
    FROM wanted p, pg_roles r, acquire q, target t
    WHERE r.oid = t.relowner
       OR r.rolsuper
       OR (p.privilege <> 'TRUNCATE'
           AND pg_has_role(r.oid,
                           (SELECT wa.oid FROM pg_roles wa WHERE wa.rolname = 'pg_write_all_data'),
                           q.mode) IS TRUE)
       OR EXISTS (SELECT 1 FROM acl a
                  WHERE a.privilege = p.privilege AND a.grantee <> 0
                    AND pg_has_role(r.oid, a.grantee, q.mode))
),
reachable AS (
    SELECT r.oid AS oid, r.rolname AS rolname
    FROM pg_roles r, acquire q
    WHERE r.rolname <> $1 AND pg_has_role($1, r.oid, q.mode)
)
SELECT w.privilege,
       (has_table_privilege($1, 'public._repobox_identity', w.privilege)
        OR (w.privilege IN ('INSERT', 'UPDATE')
            AND has_any_column_privilege($1, 'public._repobox_identity', w.privilege))) AS granted,
       (SELECT t.relowner = (SELECT r.oid FROM pg_roles r WHERE r.rolname = $1) FROM target t) AS owns,
       EXISTS (SELECT 1 FROM acl a WHERE a.privilege = w.privilege AND a.grantee = 0) AS public_grant,
       (SELECT r.rolsuper FROM pg_roles r WHERE r.rolname = $1) AS self_superuser,
       (w.privilege <> 'TRUNCATE'
        AND pg_has_role($1, (SELECT wa.oid FROM pg_roles wa WHERE wa.rolname = 'pg_write_all_data'),
                        'USAGE') IS TRUE) AS self_write_all,
       COALESCE((SELECT array_agg(DISTINCT pg_get_userbyid(a.grantee) ORDER BY pg_get_userbyid(a.grantee))
                 FROM acl a
                 WHERE a.privilege = w.privilege AND a.grantee <> 0
                   AND pg_has_role($1, a.grantee, 'USAGE')), ARRAY[]::text[]) AS grantees,
       COALESCE((SELECT array_agg(rr.rolname ORDER BY rr.rolname)
                 FROM reachable rr
                 WHERE EXISTS (SELECT 1 FROM writers x
                               WHERE x.privilege = w.privilege AND x.oid = rr.oid)),
                ARRAY[]::text[]) AS settable,
       COALESCE((SELECT array_agg(DISTINCT d.rolname ORDER BY d.rolname)
                 FROM pg_auth_members m JOIN pg_roles d ON d.oid = m.roleid, acquire q
                 WHERE m.member = (SELECT r.oid FROM pg_roles r WHERE r.rolname = $1)
                   AND pg_has_role($1, d.oid, q.mode)
                   AND EXISTS (SELECT 1 FROM writers x
                               WHERE x.privilege = w.privilege
                                 AND pg_has_role(d.oid, x.oid, q.mode))), ARRAY[]::text[]) AS revoke_membership
FROM wanted w
'''

def quote_identifier(value):
    if not value or '\x00' in value:
        raise RuntimeError('invalid role identifier')
    return '"' + value.replace('"', '""') + '"'

async def stamp(connection, request):
    await connection.execute('''
        CREATE TABLE IF NOT EXISTS public._repobox_identity (
            singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
            project_id text NOT NULL, environment text NOT NULL,
            provider text NOT NULL, organization text NOT NULL,
            database_name text NOT NULL, branch text NOT NULL,
            namespace text NOT NULL, source_branch text NOT NULL,
            created_at timestamptz NOT NULL DEFAULT now()
        )
    ''')
    await connection.execute('''
        INSERT INTO public._repobox_identity
          (singleton, project_id, environment, provider, organization,
           database_name, branch, namespace, source_branch)
        VALUES (true, $1, $2, $3, $4, $5, $6, $7, $8)
        ON CONFLICT (singleton) DO NOTHING
    ''', request['project_id'], request['environment'], request['provider'],
         request['organization'], request['database'], request['branch'],
         request['namespace'], request['source_branch'])
    return await verify(connection, request)

async def verify(connection, request):
    try:
        rows = await connection.fetch('''
            SELECT project_id, environment, provider, organization, database_name,
                   branch, namespace, source_branch
            FROM public._repobox_identity ORDER BY created_at DESC LIMIT 2
        ''')
    except asyncpg.UndefinedTableError:
        return {'status': 'missing'}
    if len(rows) != 1:
        return {'status': 'missing'}
    row = rows[0]
    actual = {
        'project_id': row['project_id'], 'environment': row['environment'],
        'provider': row['provider'], 'organization': row['organization'],
        'database': row['database_name'], 'branch': row['branch'],
        'namespace': row['namespace'], 'source_branch': row['source_branch'],
    }
    base_names = {'preprod', 'main', 'prod', request['base_branch']}
    if actual['source_branch'] in base_names or actual['branch'] in base_names:
        return {'status': 'refused_base_environment'}
    expected = {key: request[key] for key in actual}
    return {'status': 'matching' if actual == expected else 'mismatched'}

async def runtime_role(connection, role, password):
    row = await connection.fetchrow(ROLE_QUERY, role)
    if row is None:
        await connection.execute(f'CREATE ROLE {quote_identifier(role)} LOGIN')
        row = await connection.fetchrow(ROLE_QUERY, role)
    if row is None:
        raise RuntimeError('runtime role missing after create')
    if row['rolsuper'] or row['rolbypassrls'] or row['rolreplication']:
        raise RuntimeError('runtime role has elevated flags')
    quoted_password = await connection.fetchval('SELECT quote_literal($1::text)', password)
    await connection.execute(
        f'ALTER ROLE {quote_identifier(role)} WITH LOGIN NOCREATEDB NOCREATEROLE PASSWORD {quoted_password}'
    )
    row = await connection.fetchrow(ROLE_QUERY, role)
    if row is None or row['rolsuper'] or row['rolbypassrls'] or row['rolreplication'] or row['rolcreatedb'] or row['rolcreaterole'] or not row['rolcanlogin']:
        raise RuntimeError('runtime role failed post-check')
    # The stamp is written by this privileged connection, which owns the table,
    # so the runtime role cannot read its own branch identity without an
    # explicit grant. Read is all it gets: the identity gate is only worth
    # anything if the role being gated cannot rewrite what it is checked
    # against. The revoke is not redundant with granting only SELECT -- it is
    # what makes a role that was granted more elsewhere converge back.
    await connection.execute(
        f'GRANT SELECT ON public._repobox_identity TO {quote_identifier(role)}'
    )
    await connection.execute(
        f'REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON public._repobox_identity FROM {quote_identifier(role)}'
    )
    # Revoking only removes what was granted to this role directly. Write access
    # inherited through a group, or granted to PUBLIC, survives it -- and
    # repobox deliberately does not revoke from PUBLIC, because tightening it
    # reaches every role on the database. So check what the role can actually do
    # and say so, rather than assuming the revoke converged.
    retained = []
    for row in await connection.fetch(WRITE_PRIVILEGE_QUERY, role):
        settable = list(row['settable'] or [])
        if not row['granted'] and not settable:
            continue
        retained.append({
            'privilege': row['privilege'],
            'owns': bool(row['owns']),
            'public_grant': bool(row['public_grant']),
            'self_superuser': bool(row['self_superuser']),
            'self_write_all': bool(row['self_write_all']),
            'grantees': list(row['grantees'] or []),
            'settable': settable,
            'revoke_membership': list(row['revoke_membership'] or []),
        })
    if retained:
        return {'status': 'runtime_role_writable', 'retained': retained}
    return {'status': 'matching'}

async def main():
    request = json.loads(os.environ['REPOBOX_STAMP_REQUEST'])
    operation = os.environ['REPOBOX_STAMP_OPERATION']
    connection = await asyncpg.connect(dsn=os.environ['REPOBOX_STAMP_DATABASE_URL'], ssl=True, timeout=20)
    try:
        if operation == 'write':
            result = await stamp(connection, request)
        elif operation == 'verify':
            result = await verify(connection, request)
        elif operation == 'runtime_role':
            result = await verify(connection, request)
            if result['status'] == 'matching':
                result = await runtime_role(connection, os.environ['REPOBOX_STAMP_ROLE'], os.environ['REPOBOX_STAMP_PASSWORD'])
        elif operation == 'inspect':
            try:
                rows = await connection.fetch('''
                    SELECT project_id, environment, provider, organization, database_name,
                           branch, namespace, source_branch
                    FROM public._repobox_identity ORDER BY created_at DESC LIMIT 2
                ''')
            except asyncpg.UndefinedTableError:
                rows = []
            if len(rows) != 1:
                result = {'status': 'missing'}
            else:
                row = rows[0]
                result = {'status': 'identity', 'identity': {
                    'project_id': row['project_id'], 'environment': row['environment'],
                    'provider': row['provider'], 'organization': row['organization'],
                    'database_name': row['database_name'], 'branch': row['branch'],
                    'namespace': row['namespace'], 'source_branch': row['source_branch'],
                }}
        else:
            raise RuntimeError('unknown identity stamp operation')
    finally:
        await connection.close()
    print(json.dumps(result, separators=(',', ':')))

asyncio.run(main())
"#;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StampRequest {
    pub project_id: Uuid,
    pub environment: String,
    pub provider: String,
    pub organization: String,
    pub database: String,
    pub branch: String,
    pub namespace: String,
    pub source_branch: String,
    pub base_branch: String,
}

/// Non-secret data read from exactly one `_repobox_identity` row.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StampIdentity {
    pub project_id: Uuid,
    pub environment: String,
    pub provider: String,
    pub organization: String,
    pub database_name: String,
    pub branch: String,
    pub namespace: String,
    pub source_branch: String,
}

impl StampRequest {
    #[must_use]
    pub fn json(&self) -> String {
        serde_json::to_string(self).expect("stamp request is serializable")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Write,
    Verify,
    RuntimeRole,
    Inspect,
}

impl Operation {
    const fn env_value(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Verify => "verify",
            Self::RuntimeRole => "runtime_role",
            Self::Inspect => "inspect",
        }
    }
}

#[derive(Debug, Deserialize)]
struct RunnerResponse {
    status: String,
    #[serde(default)]
    identity: Option<StampIdentity>,
    /// Write access on the identity stamp that the runtime role still holds
    /// after the revoke, with what confers it.
    #[serde(default)]
    retained: Vec<RetainedPrivilege>,
}

/// One write privilege the runtime role can still exercise on the stamp.
#[derive(Debug, Deserialize)]
struct RetainedPrivilege {
    privilege: String,
    /// The role owns the table, so the privilege is implicit and no grant
    /// appears in the ACL.
    #[serde(default)]
    owns: bool,
    /// Whether the `PUBLIC` pseudo-grantee carries it, which is a different
    /// thing from a role that happens to be named `PUBLIC`.
    #[serde(default)]
    public_grant: bool,
    /// The runtime role is a superuser, which writes every table with no ACL
    /// entry to point at. The role post-check refuses this earlier, so reaching
    /// here means something changed it since.
    #[serde(default)]
    self_superuser: bool,
    /// The runtime role belongs to `pg_write_all_data`, which writes every
    /// table's rows and likewise appears in no ACL.
    #[serde(default)]
    self_write_all: bool,
    /// Real roles whose grant the runtime role inherits. Never the pseudo
    /// grantee, so every name here is quoted when a statement is built.
    ///
    /// A list rather than a joined string, because a role name may legally
    /// contain the delimiter any joining would pick.
    #[serde(default)]
    grantees: Vec<String>,
    /// Roles holding it that the runtime role can reach with `SET ROLE`, which
    /// it can do whether or not the membership grants inheritance.
    #[serde(default)]
    settable: Vec<String>,
    /// The runtime role's *direct* memberships that open a path to `settable`.
    /// In a chain the holder is not a direct membership, so revoking the holder
    /// would do nothing; this is what actually cuts the path.
    #[serde(default)]
    revoke_membership: Vec<String>,
}

impl RetainedPrivilege {
    fn source(&self) -> String {
        let mut sources = Vec::new();
        if self.owns {
            sources.push("table ownership".to_owned());
        }
        if self.public_grant {
            sources.push("a grant to PUBLIC".to_owned());
        }
        if self.self_superuser {
            sources.push("being a superuser".to_owned());
        }
        if self.self_write_all {
            sources.push("membership of pg_write_all_data".to_owned());
        }
        if !self.grantees.is_empty() {
            sources.push(format!("a grant to {}", name_list(&self.grantees)));
        }
        if !self.settable.is_empty() {
            sources.push(format!("SET ROLE to {}", name_list(&self.settable)));
        }
        if sources.is_empty() {
            return "an undetermined grant".to_owned();
        }
        sources.join(" and ")
    }
}

pub async fn write_stamp(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    cancellation: &OperationCancellation,
) -> Result<()> {
    validate_request(request)?;
    let result = Box::pin(run(
        repository,
        direct_url,
        request,
        Operation::Write,
        None,
        cancellation,
    ))
    .await?;
    interpret_identity(result)
}

pub async fn verify_stamp(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    cancellation: &OperationCancellation,
) -> Result<()> {
    validate_request(request)?;
    let result = Box::pin(run(
        repository,
        direct_url,
        request,
        Operation::Verify,
        None,
        cancellation,
    ))
    .await?;
    interpret_identity(result)
}

fn interpret_identity(result: RunnerResponse) -> Result<()> {
    match result.status.as_str() {
        "matching" => Ok(()),
        "missing" => Err(stamp_error(
            "identity_stamp_missing",
            "the database branch has no single _repobox_identity stamp",
            "Do not hand off credentials. Recreate the sandbox branch from Repobox.",
        )),
        "mismatched" => Err(stamp_error(
            "identity_stamp_mismatch",
            "the database branch identity stamp does not match this Repobox environment",
            "Do not hand off credentials. Recreate the sandbox branch from Repobox.",
        )),
        "refused_base_environment" => Err(stamp_error(
            "identity_stamp_refused_base_environment",
            "the database identity stamp names a base environment",
            "Do not hand off credentials or run migrations against a base environment.",
        )),
        _ => Err(runner_protocol_error()),
    }
}

pub async fn provision_runtime_role(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    role: &str,
    password: &str,
    cancellation: &OperationCancellation,
) -> Result<Url> {
    validate_request(request)?;
    let result = Box::pin(run(
        repository,
        direct_url,
        request,
        Operation::RuntimeRole,
        Some((role, password)),
        cancellation,
    ))
    .await?;
    refuse_writable_stamp(role, &result)?;
    interpret_identity(result)?;
    runtime_url(direct_url, role, password)
}

/// Refuse the handoff when the role being gated can rewrite the record that
/// gates it.
///
/// `public._repobox_identity` is repobox's own gate record, not the operator's
/// data, so declining to act here would not be deference -- it would be handing
/// out credentials for a branch whose identity the holder can forge, which is
/// what prune and ownership are decided from. Every other gate in this codebase
/// fails closed; this one has no reason to be the exception, and there is
/// deliberately no flag to override it.
/// Render role names for a human-readable message.
///
/// Only for prose: names are carried as a list precisely because a comma is a
/// legal character in one, so nothing may parse this back apart.
fn name_list(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every name reaching this is a real role, including one named `PUBLIC`, so it
/// is always quoted. The pseudo-grantee is carried as a flag and rendered bare.
fn quote_role(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn refuse_writable_stamp(role: &str, result: &RunnerResponse) -> Result<()> {
    if result.status != "runtime_role_writable" {
        return Ok(());
    }
    if result.retained.is_empty() {
        return Err(runner_protocol_error());
    }

    let findings = result
        .retained
        .iter()
        .map(|retained| format!("{} through {}", retained.privilege, retained.source()))
        .collect::<Vec<_>>()
        .join(", ");

    // Group by what confers the privilege so the suggestion is the revoke the
    // operator can paste, not a description of one.
    let mut by_grantee = std::collections::BTreeMap::<&str, Vec<&str>>::new();
    let mut public_privileges = Vec::<&str>::new();
    let mut superuser = false;
    let mut memberships = std::collections::BTreeSet::<&str>::new();
    let mut owned = false;
    for retained in &result.retained {
        if retained.owns {
            owned = true;
        }
        if retained.public_grant {
            public_privileges.push(&retained.privilege);
        }
        if retained.self_superuser {
            superuser = true;
        }
        for grantee in &retained.grantees {
            by_grantee
                .entry(grantee.as_str())
                .or_default()
                .push(&retained.privilege);
        }
        // Cut the SET ROLE path by dropping the membership, not the group's
        // table grant: the group may hold write legitimately for other work,
        // and it is this role's membership in it that is wrong.
        memberships.extend(retained.revoke_membership.iter().map(String::as_str));
    }
    let mut remedies = Vec::new();
    if !public_privileges.is_empty() {
        // Bare, because this is the pseudo-grantee. A role named `PUBLIC` would
        // need quoting, and quoting the wrong one of the two silently revokes
        // nothing that matters.
        remedies.push(format!(
            "REVOKE {} ON public._repobox_identity FROM PUBLIC;",
            public_privileges.join(", ")
        ));
    }
    remedies.extend(
        by_grantee
            .into_iter()
            // A group the runtime role only reaches through a membership is
            // already cut by revoking that membership. Revoking the group's
            // table privilege as well would strip it from every other member to
            // fix one role's access, so the membership revoke is the whole
            // remedy.
            .filter(|(grantee, _)| !memberships.contains(grantee))
            .map(|(grantee, privileges)| {
                format!(
                    "REVOKE {} ON public._repobox_identity FROM {};",
                    privileges.join(", "),
                    quote_role(grantee)
                )
            }),
    );
    for membership in memberships {
        remedies.push(format!(
            "REVOKE {} FROM \"{}\";",
            quote_role(membership),
            role.replace('"', "\"\"")
        ));
    }
    if owned {
        remedies.push(format!(
            "ALTER TABLE public._repobox_identity OWNER TO a role other than `{role}`;"
        ));
    }
    if superuser {
        remedies.push(format!("ALTER ROLE {} NOSUPERUSER;", quote_role(role)));
    }
    if remedies.is_empty() {
        // Refusing without a remedy leaves an operator with nowhere to go, so
        // say that plainly rather than emitting an empty instruction.
        remedies.push(
            "inspect the role's privileges on public._repobox_identity directly; \
             Repobox could not attribute this access to a grant, a membership, \
             or ownership."
                .to_owned(),
        );
    }

    Err(stamp_error(
        "identity_stamp_runtime_role_writable",
        &format!(
            "the runtime role `{role}` can write public._repobox_identity ({findings}), so it could forge the branch identity it is gated on"
        ),
        &format!(
            "Do not hand off credentials. Run: {} then retry `repobox stack up`.",
            remedies.join(" ")
        ),
    ))
}

pub async fn inspect_stamp(
    repository: &Path,
    direct_url: &Url,
    cancellation: &OperationCancellation,
) -> Result<StampIdentity> {
    let request = StampRequest {
        project_id: Uuid::nil(),
        environment: "inspection".to_owned(),
        provider: "inspection".to_owned(),
        organization: "inspection".to_owned(),
        database: "inspection".to_owned(),
        branch: "inspection".to_owned(),
        namespace: "inspection".to_owned(),
        source_branch: "inspection".to_owned(),
        base_branch: "inspection-base".to_owned(),
    };
    let response = Box::pin(run(
        repository,
        direct_url,
        &request,
        Operation::Inspect,
        None,
        cancellation,
    ))
    .await?;
    match response.status.as_str() {
        "identity" => response
            .identity
            .ok_or_else(runner_protocol_error)
            .and_then(validate_inspected_identity),
        "missing" => Err(stamp_error(
            "identity_stamp_missing",
            "the database branch has no single _repobox_identity stamp",
            "Do not prune the branch automatically.",
        )),
        _ => Err(runner_protocol_error()),
    }
}

fn validate_inspected_identity(identity: StampIdentity) -> Result<StampIdentity> {
    const MAX_IDENTITY_FIELD_BYTES: usize = 255;
    if identity.project_id.is_nil() {
        return Err(runner_protocol_error());
    }
    validate_environment_name(&identity.environment).map_err(|_| runner_protocol_error())?;
    for value in [
        &identity.provider,
        &identity.organization,
        &identity.database_name,
        &identity.branch,
        &identity.namespace,
        &identity.source_branch,
    ] {
        if value.is_empty() || value.len() > MAX_IDENTITY_FIELD_BYTES || value.contains('\0') {
            return Err(runner_protocol_error());
        }
    }
    Ok(identity)
}

fn validate_request(request: &StampRequest) -> Result<()> {
    let branch = request.branch.to_ascii_lowercase();
    let source = request.source_branch.to_ascii_lowercase();
    let configured = request.base_branch.to_ascii_lowercase();
    if ["preprod", "main", "prod", configured.as_str()]
        .into_iter()
        .any(|base| branch == base || source == base)
    {
        return Err(stamp_error(
            "identity_stamp_refused_base_environment",
            "the requested database identity names a base environment",
            "Do not stamp, hand off credentials, or run migrations against a base environment.",
        ));
    }
    Ok(())
}

fn stamp_error(code: &str, message: &str, suggestion: &str) -> RepoboxError {
    RepoboxError::new(ErrorKind::Conflict, code, message).with_suggestion(suggestion)
}

fn runner_protocol_error() -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "identity_stamp_runner_protocol_invalid",
        "the managed asyncpg identity-stamp runner returned an invalid response",
    )
    .with_suggestion("Inspect the backend uv environment and retry without exposing credentials.")
}

fn runtime_url(admin_url: &Url, role: &str, password: &str) -> Result<Url> {
    let mut url = admin_url.clone();
    url.set_username(role).map_err(|()| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "identity_stamp_runtime_url_invalid",
            "the runtime role cannot be encoded in the branch URL",
        )
        .with_suggestion("Do not hand off credentials. Inspect the provider direct URL and retry with a valid PostgreSQL branch URL.")
    })?;
    url.set_password(Some(password)).map_err(|()| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "identity_stamp_runtime_url_invalid",
            "the runtime password cannot be encoded in the branch URL",
        )
        .with_suggestion("Do not hand off credentials. Inspect the provider direct URL and retry with a valid PostgreSQL branch URL.")
    })?;
    Ok(url)
}

async fn run(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    operation: Operation,
    role_password: Option<(&str, &str)>,
    cancellation: &OperationCancellation,
) -> Result<RunnerResponse> {
    Box::pin(run_with_settings(
        repository,
        direct_url,
        request,
        operation,
        role_password,
        cancellation,
        &RunnerSettings::production(),
    ))
    .await
}

struct RunnerSettings {
    timeout: Duration,
    output_limit: usize,
    cleanup_timeout: Duration,
    environment: Vec<(OsString, OsString)>,
}

impl RunnerSettings {
    fn production() -> Self {
        Self {
            timeout: RUNNER_TIMEOUT,
            output_limit: RUNNER_OUTPUT_LIMIT,
            cleanup_timeout: RUNNER_CLEANUP_TIMEOUT,
            environment: ["PATH", "HOME", "XDG_CACHE_HOME", "UV_CACHE_DIR"]
                .into_iter()
                .filter_map(|name| std::env::var_os(name).map(|value| (name.into(), value)))
                .collect(),
        }
    }

    fn path(&self) -> Option<&std::ffi::OsStr> {
        self.environment
            .iter()
            .find(|(name, _)| name == "PATH")
            .map(|(_, value)| value.as_os_str())
    }
}

async fn run_with_settings(
    repository: &Path,
    direct_url: &Url,
    request: &StampRequest,
    operation: Operation,
    role_password: Option<(&str, &str)>,
    cancellation: &OperationCancellation,
    settings: &RunnerSettings,
) -> Result<RunnerResponse> {
    cancellation.check()?;
    let resolved = resolve_stamp_runner(repository)?;
    require_uv(settings.path())?;
    let private_cwd = PrivateRunnerDirectory::create()?;
    let mut redactor = SecretRedactor::default();
    redactor.add(direct_url.as_str());
    if let Some(password) = direct_url.password() {
        redactor.add(password);
    }
    if let Some((_, password)) = role_password {
        redactor.add(password);
    }
    let command = runner_command(
        &resolved,
        direct_url,
        request,
        operation,
        role_password,
        &settings.environment,
        private_cwd.path(),
    );
    let mut child =
        StampChild::spawn(command).map_err(|error| runner_spawn_error(&redactor, error))?;
    let result = async {
        let mut stdin = child.child.stdin.take().ok_or_else(runner_protocol_error)?;
        stdin
            .write_all(ASYNCPG_PROGRAM.as_bytes())
            .await
            .map_err(|error| runner_spawn_error(&redactor, error))?;
        stdin
            .shutdown()
            .await
            .map_err(|error| runner_spawn_error(&redactor, error))?;
        drop(stdin);
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or_else(runner_protocol_error)?;
        let stderr = child
            .child
            .stderr
            .take()
            .ok_or_else(runner_protocol_error)?;
        let (status, stdout, stderr) = tokio::try_join!(
            child.child.wait(),
            Box::pin(read_bounded(stdout, settings.output_limit)),
            Box::pin(read_bounded(stderr, settings.output_limit)),
        )?;
        if !status.success() {
            return Err(RepoboxError::new(
                ErrorKind::Runtime,
                "identity_stamp_runner_failed",
                redactor.redact(&format!("managed asyncpg runner exited with {status}: {}", String::from_utf8_lossy(&stderr).trim())),
            ).with_suggestion("Inspect the managed backend uv environment, then retry without exposing credentials."));
        }
        serde_json::from_slice::<RunnerResponse>(&stdout).map_err(|_| runner_protocol_error())
    };
    let outcome = tokio::select! {
        outcome = tokio::time::timeout(settings.timeout, result) => if let Ok(outcome) = outcome {
            outcome
        } else {
            Err(RepoboxError::new(ErrorKind::Runtime, "identity_stamp_runner_timeout", "the managed asyncpg identity-stamp runner timed out").with_suggestion("Inspect the branch health and retry."))
        },
        () = cancellation.cancelled() => {
            Err(cancellation
                .check()
                .expect_err("cancelled() implies check() fails"))
        }
    };
    let cleanup = child.terminate_and_reap(settings.cleanup_timeout).await;
    finish_runner_cleanup(outcome, cleanup)
}

fn finish_runner_cleanup(
    outcome: Result<RunnerResponse>,
    cleanup: Result<()>,
) -> Result<RunnerResponse> {
    match (outcome, cleanup) {
        (outcome, Ok(())) => outcome,
        (Err(error), Err(cleanup_error)) if error.code == "operation_interrupted" => {
            Err(RepoboxError::new(
                ErrorKind::Runtime,
                "operation_interrupted_cleanup_incomplete",
                format!(
                    "the identity-stamp runner was interrupted but cleanup could not be proven: {}",
                    cleanup_error.message
                ),
            )
            .with_suggestion(
                "Inspect the named process group before resuming the exact durable job.",
            ))
        }
        (_, Err(cleanup_error)) => Err(cleanup_error),
    }
}

fn runner_command(
    runner: &ResolvedStampRunner,
    direct_url: &Url,
    request: &StampRequest,
    operation: Operation,
    role_password: Option<(&str, &str)>,
    environment: &[(OsString, OsString)],
    private_cwd: &Path,
) -> Command {
    let mut command = Command::new("uv");
    command
        .args(["run", "--frozen", "--project"])
        .arg(&runner.root)
        .arg("--package")
        .arg(&runner.package)
        .args(["python", "-"])
        .current_dir(private_cwd)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in environment {
        command.env(name, value);
    }
    command
        .env("REPOBOX_STAMP_DATABASE_URL", direct_url.as_str())
        .env("REPOBOX_STAMP_REQUEST", request.json())
        .env("REPOBOX_STAMP_OPERATION", operation.env_value());
    if let Some((role, password)) = role_password {
        command
            .env("REPOBOX_STAMP_ROLE", role)
            .env("REPOBOX_STAMP_PASSWORD", password);
    }
    command
}

struct PrivateRunnerDirectory {
    path: PathBuf,
}

impl PrivateRunnerDirectory {
    fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("repobox-stamp-{}", Uuid::new_v4().simple()));
        std::fs::create_dir(&path).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "identity_stamp_private_cwd_failed",
                format!("could not create a private identity-stamp working directory: {error}"),
            )
            .with_suggestion("Check the private temporary directory permissions and retry.")
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).map_err(
                |error| {
                    let _ = std::fs::remove_dir(&path);
                    RepoboxError::new(
                        ErrorKind::Runtime,
                        "identity_stamp_private_cwd_failed",
                        format!("could not secure the identity-stamp working directory: {error}"),
                    )
                    .with_suggestion("Check the private temporary directory permissions and retry.")
                },
            )?;
        }
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateRunnerDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ResolvedStampRunner {
    root: PathBuf,
    package: String,
}

#[derive(Deserialize)]
struct UvLock {
    #[serde(default)]
    package: Vec<UvLockPackage>,
}

#[derive(Deserialize)]
struct UvLockPackage {
    name: String,
    #[serde(default)]
    source: Option<UvLockSource>,
}

#[derive(Deserialize)]
struct UvLockSource {
    #[serde(default)]
    editable: Option<String>,
}

fn resolve_stamp_runner(repository: &Path) -> Result<ResolvedStampRunner> {
    let manifest = discover_workspace(repository).ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "identity_stamp_workspace_missing",
            "a workspace manifest is required to locate the managed identity-stamp runtime",
        )
        .with_suggestion(format!(
            "Run from a workspace containing {WORKSPACE_FILE_NAME}, or set stamp_runner.member and stamp_runner.package."
        ))
    })?;
    let workspace = WorkspaceConfig::load(&manifest)?;
    let runner = workspace.stamp_runner.clone().unwrap_or(StampRunnerConfig {
        member: StampRunnerConfig::IMPLICIT_MEMBER.to_owned(),
        package: StampRunnerConfig::IMPLICIT_PACKAGE.to_owned(),
    });
    let matches = workspace
        .members
        .iter()
        .filter(|member| member.name == runner.member)
        .collect::<Vec<_>>();
    let [member] = matches.as_slice() else {
        return Err(RepoboxError::new(
            ErrorKind::Usage,
            "identity_stamp_backend_member_missing",
            format!(
                "the workspace must resolve exactly one member named `{}` for stamp_runner.member",
                runner.member
            ),
        )
        .with_suggestion(
            "Set stamp_runner.member to a declared members[] name and stamp_runner.package to that member's locked uv package.",
        ));
    };
    let parent = manifest.parent().expect("workspace manifest has parent");
    let workspace_root = canonical_directory(parent, "workspace root")?;
    let root = confined_member_root(&workspace_root, &member.path)?;
    for name in ["pyproject.toml", "uv.lock"] {
        if !root.join(name).is_file() {
            return Err(runtime_missing(format!(
                "stamp_runner.member `{}` is missing {name} at its confined root",
                runner.member
            )));
        }
    }
    prove_locked_editable_package(&root, &runner.package)?;
    Ok(ResolvedStampRunner {
        root,
        package: runner.package,
    })
}

fn confined_member_root(workspace_root: &Path, member_path: &Path) -> Result<PathBuf> {
    if member_path.is_absolute()
        || member_path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return Err(runtime_missing(
            "stamp_runner.member path escapes the workspace root",
        ));
    }
    let member_root =
        canonical_directory(&workspace_root.join(member_path), "stamp_runner.member")?;
    if !member_root.starts_with(workspace_root) {
        return Err(runtime_missing(
            "the canonical stamp_runner.member path escapes the workspace root",
        ));
    }
    Ok(member_root)
}

fn prove_locked_editable_package(member_root: &Path, package: &str) -> Result<()> {
    let raw =
        std::fs::read_to_string(member_root.join("uv.lock")).map_err(backend_runtime_read_error)?;
    let lock: UvLock = toml::from_str(&raw)
        .map_err(|_| runtime_missing("stamp_runner.member uv.lock is not valid TOML"))?;
    let matches = lock
        .package
        .iter()
        .filter(|entry| entry.name == package)
        .collect::<Vec<_>>();
    let [entry] = matches.as_slice() else {
        return Err(runtime_missing(format!(
            "stamp_runner.package `{package}` is not a unique locked package"
        )));
    };
    let Some(editable) = entry
        .source
        .as_ref()
        .and_then(|source| source.editable.as_deref())
        .filter(|path| !path.is_empty())
    else {
        return Err(runtime_missing(format!(
            "stamp_runner.package `{package}` is not a locked editable package"
        )));
    };
    let editable_path = Path::new(editable);
    if editable_path.is_absolute()
        || editable_path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return Err(runtime_missing(format!(
            "stamp_runner.package `{package}` editable source escapes the member root"
        )));
    }
    let editable_root =
        canonical_directory(&member_root.join(editable_path), "stamp_runner.package")?;
    if !editable_root.starts_with(member_root) {
        return Err(runtime_missing(format!(
            "the canonical stamp_runner.package `{package}` editable source escapes the member root"
        )));
    }
    Ok(())
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf> {
    let canonical = path.canonicalize().map_err(|error| {
        runtime_missing(format!(
            "could not resolve {label} {}: {error}",
            path.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(runtime_missing(format!(
            "{label} {} is not a directory",
            path.display()
        )));
    }
    Ok(canonical)
}

fn runtime_missing(message: impl Into<String>) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Usage,
        "identity_stamp_backend_runtime_missing",
        message.into(),
    )
    .with_suggestion(
        "Restore pyproject.toml and uv.lock at the confined stamp_runner.member root, and set stamp_runner.package to a locked editable uv package.",
    )
}

fn backend_runtime_read_error(error: std::io::Error) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "identity_stamp_backend_runtime_missing",
        error.to_string(),
    )
    .with_suggestion(
        "Restore readable pyproject.toml and uv.lock at the confined stamp_runner.member root before requesting credentials.",
    )
}

fn require_uv(path: Option<&std::ffi::OsStr>) -> Result<()> {
    let path = path.ok_or_else(|| {
        RepoboxError::new(
            ErrorKind::Usage,
            "identity_stamp_uv_missing",
            "uv is unavailable before branch credential handoff",
        )
        .with_suggestion("Install uv and retry from the managed backend workspace.")
    })?;
    let candidate = std::env::split_paths(path)
        .map(|directory| directory.join("uv"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "identity_stamp_uv_missing",
                "uv is unavailable before branch credential handoff",
            )
            .with_suggestion("Install uv and retry from the managed backend workspace.")
        })?;
    let _ = candidate;
    Ok(())
}

async fn read_bounded<R>(mut reader: R, output_limit: usize) -> std::io::Result<Vec<u8>>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        let count = reader.read(&mut chunk).await?;
        if count == 0 {
            return Ok(bytes);
        }
        if bytes.len().saturating_add(count) > output_limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "identity stamp runner output exceeded its bound",
            ));
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
}

fn runner_spawn_error(redactor: &SecretRedactor, error: std::io::Error) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "identity_stamp_runner_spawn_failed",
        redactor.redact(&error.to_string()),
    )
    .with_suggestion("Install the locked backend runtime and retry without exposing credentials.")
}

struct StampChild {
    child: Child,
    #[cfg(unix)]
    group_leader: Child,
    #[cfg(unix)]
    process_group: Option<nix::unistd::Pid>,
    active: bool,
}

impl StampChild {
    #[cfg(unix)]
    fn spawn(mut command: Command) -> std::io::Result<Self> {
        // Keep a dedicated group leader alive until cleanup completes. The uv
        // leader may be reaped for status without opening a PGID-reuse window.
        let mut leader_command = Command::new("/bin/sleep");
        leader_command
            .env_clear()
            .arg("2147483647")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        let mut group_leader = leader_command.spawn()?;
        let Some(process_group) = group_leader
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .map(nix::unistd::Pid::from_raw)
        else {
            let _ = group_leader.start_kill();
            return Err(std::io::Error::other(
                "could not establish an identity-stamp process group",
            ));
        };
        command
            .kill_on_drop(true)
            .process_group(process_group.as_raw());
        let child = command.spawn().inspect_err(|_| {
            let _ = nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL);
            let _ = group_leader.start_kill();
        })?;
        Ok(Self {
            child,
            group_leader,
            process_group: Some(process_group),
            active: true,
        })
    }

    #[cfg(not(unix))]
    fn spawn(_command: Command) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "identity-stamp process-tree supervision is unavailable",
        ))
    }

    async fn terminate_and_reap(&mut self, timeout: Duration) -> Result<()> {
        #[cfg(unix)]
        if let Some(process_group) = self.process_group {
            match nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                Err(error) => {
                    return Err(runner_cleanup_error(
                        process_group.as_raw(),
                        &error.to_string(),
                    ));
                }
            }
        }
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => self.child.start_kill().map_err(|error| {
                runner_cleanup_error(child_process_id(&self.child), &error.to_string())
            })?,
            Err(error) => {
                return Err(runner_cleanup_error(
                    child_process_id(&self.child),
                    &error.to_string(),
                ));
            }
        }
        tokio::time::timeout(timeout, self.child.wait())
            .await
            .map_err(|_| {
                runner_cleanup_error(child_process_id(&self.child), "bounded reap timed out")
            })?
            .map_err(|error| {
                runner_cleanup_error(child_process_id(&self.child), &error.to_string())
            })?;
        #[cfg(unix)]
        {
            match self.group_leader.start_kill() {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
                Err(error) => {
                    return Err(runner_cleanup_error(
                        self.process_group.map_or(0, nix::unistd::Pid::as_raw),
                        &error.to_string(),
                    ));
                }
            }
            tokio::time::timeout(timeout, self.group_leader.wait())
                .await
                .map_err(|_| {
                    runner_cleanup_error(
                        self.process_group.map_or(0, nix::unistd::Pid::as_raw),
                        "sentinel reap timed out",
                    )
                })?
                .map_err(|error| {
                    runner_cleanup_error(
                        self.process_group.map_or(0, nix::unistd::Pid::as_raw),
                        &error.to_string(),
                    )
                })?;
            self.process_group = None;
        }
        self.active = false;
        Ok(())
    }
}

impl Drop for StampChild {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(unix)]
        if let Some(process_group) = self.process_group {
            let _ = nix::sys::signal::killpg(process_group, nix::sys::signal::Signal::SIGKILL);
            let _ = self.group_leader.start_kill();
        }
        let _ = self.child.start_kill();
    }
}

fn child_process_id(child: &Child) -> i32 {
    child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .unwrap_or(0)
}

fn runner_cleanup_error(group: i32, detail: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "identity_stamp_runner_cleanup_incomplete",
        format!("identity-stamp process group {group} may remain: {detail}"),
    )
    .with_suggestion("Inspect the named process group before retrying credential handoff.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn request() -> StampRequest {
        StampRequest {
            project_id: Uuid::nil(),
            environment: "feature".to_owned(),
            provider: "xata".to_owned(),
            organization: "org".to_owned(),
            database: "project".to_owned(),
            branch: "rbx-feature".to_owned(),
            namespace: "rbx-feature".to_owned(),
            source_branch: "feature".to_owned(),
            base_branch: "preprod".to_owned(),
        }
    }

    #[test]
    fn stamp_contract() {
        let program = ASYNCPG_PROGRAM;
        assert!(program.contains("import asyncpg"));
        assert!(program.contains("ssl=True"));
        assert!(program.contains("CREATE TABLE IF NOT EXISTS public._repobox_identity"));
        assert!(program.contains("ON CONFLICT (singleton) DO NOTHING"));
        assert!(program.contains("UndefinedTableError"));
        assert!(program.contains("refused_base_environment"));
        assert!(!program.contains("psql"));
        assert!(!program.contains("psycopg"));
    }

    /// The stamp is written by the privileged connection that owns the table,
    /// so without a grant the runtime role cannot read the identity it is
    /// gated on -- and with the wrong grant it could rewrite it.
    #[test]
    fn the_runtime_role_is_granted_read_of_the_stamp_and_nothing_more() {
        let program = ASYNCPG_PROGRAM;
        assert!(
            program
                .contains("GRANT SELECT ON public._repobox_identity TO {quote_identifier(role)}"),
            "the runtime role must be granted read of the stamp"
        );
        assert!(
            program.contains(
                "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON public._repobox_identity FROM {quote_identifier(role)}"
            ),
            "write access to the stamp must be revoked, not merely withheld"
        );

        // Every grant in the program is a SELECT: an identity gate the gated
        // role can rewrite proves nothing.
        for line in program
            .lines()
            .filter(|line| line.contains("GRANT ") && line.contains(" ON public._repobox_identity"))
        {
            let Some((privileges, _)) = line
                .split_once("GRANT ")
                .and_then(|(_, rest)| rest.split_once(" ON "))
            else {
                panic!("unparsable grant: {line}");
            };
            assert_eq!(privileges, "SELECT", "{line}");
        }

        // The role identifier is quoted rather than interpolated raw.
        assert!(!program.contains("GRANT SELECT ON public._repobox_identity TO {role}"));
    }

    /// Revoking only removes what was granted to the role directly, so on its
    /// own it leaves inherited and PUBLIC write access unrevoked *and*
    /// unnoticed. Repobox will not revoke from PUBLIC -- that reaches every
    /// role on the database -- so the least it can do is look.
    #[test]
    fn effective_write_access_is_checked_after_the_revoke_rather_than_assumed() {
        let program = ASYNCPG_PROGRAM;
        let write_query = program
            .split_once("WRITE_PRIVILEGE_QUERY = '''")
            .and_then(|(_, rest)| rest.split_once("'''"))
            .map(|(query, _)| query)
            .expect("the write-privilege query is present");
        assert!(
            program.contains("has_table_privilege($1, 'public._repobox_identity', w.privilege)"),
            "effective privilege must be resolved through has_table_privilege, \
             which follows role membership and PUBLIC"
        );
        for privilege in ["INSERT", "UPDATE", "DELETE", "TRUNCATE"] {
            assert!(
                program.contains(privilege),
                "the effective check must cover {privilege}"
            );
        }
        // Exercisable-now is not the whole question: a membership that only
        // grants SET ROLE confers write one statement later.
        assert!(
            program.contains("pg_has_role($1, r.oid, q.mode)"),
            "the oracle must cover roles reachable by SET ROLE, not only inherited ones"
        );
        // 'MEMBER' reports the membership while ignoring whether it can be
        // assumed, so a `WITH SET FALSE` grant would refuse a handoff over a
        // path SET ROLE actually denies.
        assert!(
            program.contains("THEN 'SET' ELSE 'MEMBER' END"),
            "reachability must be asked as 'SET', falling back only where the server lacks it"
        );
        assert!(
            program.contains("server_version_num") && program.contains("160000"),
            "the fallback must be gated on the server version that introduced 'SET'"
        );
        // Attribution comes from the ACL, not from probing each role: a grant to
        // PUBLIC makes has_table_privilege true for every role on the server,
        // which would blame an innocent membership for access the runtime role
        // already holds directly.
        assert!(
            program.contains("pg_has_role(r.oid, a.grantee, q.mode)"),
            "a reachable role counts only when it can reach a grantee holding the privilege"
        );
        // The rule itself: has_table_privilege answers whether the runtime role
        // has access, and is asked only of it. Asking it of a candidate role
        // folds PUBLIC into the answer, which is how an innocent membership ends
        // up blamed for a database-wide grant.
        assert!(
            !program.contains("has_table_privilege(r.oid"),
            "attribution must read the ACL, never probe a candidate role"
        );
        // Authority that writes every table leaves no ACL entry to read, so it
        // is checked as a property of the role instead.
        // Each site is asserted separately: implicit authority has to be asked of
        // reachable roles *and* of the runtime role itself, and a check present
        // at one site says nothing about the other.
        // Asserted by section rather than by counting occurrences: a count is a
        // proxy that passes when the same string survives somewhere unrelated.
        let writers = write_query
            .split_once("writers AS (")
            .and_then(|(_, rest)| rest.split_once("),"))
            .map(|(block, _)| block)
            .expect("the writers definition is present");
        assert!(
            writers.contains("r.rolsuper"),
            "a superuser writes every table, with no ACL entry to find"
        );
        assert!(
            writers.contains("'pg_write_all_data'"),
            "pg_write_all_data writes every table's rows, with no ACL entry to find"
        );
        assert!(
            write_query.contains("AS self_superuser") && write_query.contains("AS self_write_all"),
            "the runtime role's own implicit authority must be reported too"
        );
        assert!(
            program.contains("w.privilege <> 'TRUNCATE'"),
            "pg_write_all_data does not confer TRUNCATE, so it must be asked per privilege"
        );
        // A column-level grant rewrites the row while has_table_privilege reads
        // false, so the oracle has to ask the column form too -- and only for
        // the two privileges that have one.
        assert!(
            program
                .contains("has_any_column_privilege($1, 'public._repobox_identity', w.privilege)"),
            "column-level write access must be detected"
        );
        assert!(
            program.contains("w.privilege IN ('INSERT', 'UPDATE')"),
            "only INSERT and UPDATE have a column form; the others error"
        );
        assert!(
            program.contains("att.attacl"),
            "attribution must read column grants as well as table grants"
        );
        // One reachability definition. Every authority source is evaluated
        // against the same `writers` set, so a source cannot drift into asking
        // a different question from the one beside it.
        assert!(
            program.contains("writers AS (") && program.contains("reachable AS ("),
            "reachability and write-authority must each be defined once"
        );
        assert_eq!(
            program.matches("q.mode").count(),
            5,
            "every reachability test must use the single mode, not a mix of SET and USAGE"
        );
        // rolbypassrls bypasses row security; it grants no DML of its own, so
        // flagging it would refuse a handoff over a path that does not exist.
        // It still belongs in the role post-check, which is a different query.
        assert!(
            !write_query.contains("rolbypassrls"),
            "rolbypassrls is not a write path and must not be tested as one"
        );
        assert!(
            write_query.contains("r.rolsuper"),
            "superuser is a write path and must be tested as one"
        );
        assert!(
            program.contains("a.grantee = 0") && program.contains("AS public_grant"),
            "the PUBLIC pseudo-grantee must be identified by OID, not by name"
        );
        assert!(
            program.contains("pg_auth_members"),
            "the remedy needs the direct membership, which is where a chain is cut"
        );

        let revoke = program
            .find("REVOKE INSERT, UPDATE, DELETE, TRUNCATE")
            .expect("the revoke is present");
        let check = program
            .find("WRITE_PRIVILEGE_QUERY, role")
            .expect("the effective check is present");
        assert!(
            check > revoke,
            "the check must run after the revoke, or it reports the state the revoke was about to change"
        );

        // Detection, not mutation: the program must never revoke from PUBLIC.
        assert!(!program.contains("FROM PUBLIC"));
        assert!(!program.contains("TO PUBLIC"));
    }

    /// The finding has to name the role and the privileges, because "something
    /// is writable" is not something an operator can act on.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stamp_the_runtime_role_can_write_refuses_the_handoff() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        let clean = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-safe"),
        )
        .await
        .unwrap();
        assert_eq!(clean.status, "matching");
        assert!(clean.retained.is_empty());
        refuse_writable_stamp("pepper_app", &clean).expect("a converged role proceeds");

        let writable = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-writable"),
        )
        .await
        .unwrap();
        assert_eq!(writable.status, "runtime_role_writable");

        let error = refuse_writable_stamp("pepper_app", &writable)
            .expect_err("a role that can rewrite its own gate record is refused");
        assert_eq!(error.code, "identity_stamp_runtime_role_writable");
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert!(error.message.contains("pepper_app"), "{}", error.message);
        assert!(
            error.message.contains("public._repobox_identity"),
            "{}",
            error.message
        );
        // Every retained privilege is named with what confers it, so the
        // operator is not left to go looking for the grant.
        for privilege in ["INSERT", "UPDATE", "DELETE", "TRUNCATE"] {
            assert!(error.message.contains(privilege), "{}", error.message);
        }
        assert!(
            error.message.contains("a grant to PUBLIC"),
            "{}",
            error.message
        );

        // The suggestion is the revoke itself, not a description of one.
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains(
                "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON public._repobox_identity FROM PUBLIC;"
            ),
            "{suggestion}"
        );
        assert!(
            suggestion.contains("Do not hand off credentials"),
            "{suggestion}"
        );

        for secret in ["admin-secret", "runtime-secret"] {
            assert!(!error.message.contains(secret));
            assert!(!suggestion.contains(secret));
        }
    }

    /// A membership granted `WITH INHERIT FALSE, SET TRUE` confers nothing the
    /// role can exercise as-is, so an oracle that only asks what it can do now
    /// sees an empty finding set and lets the handoff through -- after which one
    /// `SET ROLE` gives the application write on the stamp.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_privilege_reachable_only_by_set_role_still_refuses_the_handoff() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        let settable = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-settable"),
        )
        .await
        .unwrap();
        assert_eq!(settable.status, "runtime_role_writable");

        let error = refuse_writable_stamp("pepper_app", &settable)
            .expect_err("a privilege one SET ROLE away is still write access");
        assert_eq!(error.code, "identity_stamp_runtime_role_writable");
        assert!(
            error.message.contains("SET ROLE to `writers`"),
            "{}",
            error.message
        );

        // The remedy cuts the membership, not the group's table grant: the group
        // may hold write legitimately for other work. And it names the *direct*
        // membership, because revoking the holder in a chain is a no-op.
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains("REVOKE \"mid\" FROM \"pepper_app\";"),
            "{suggestion}"
        );
        assert!(
            !suggestion.contains("REVOKE INSERT"),
            "a SET ROLE path is not cleared by revoking table privileges: {suggestion}"
        );
    }

    /// A membership the role cannot assume is not write access. `MEMBER` reports
    /// the membership regardless of its SET option, so an oracle built on it
    /// would refuse the handoff over a path `SET ROLE` denies -- and hand the
    /// operator a revoke for a privilege they never had.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_membership_that_cannot_be_assumed_is_not_treated_as_write_access() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        let unusable = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-member-not-settable"),
        )
        .await
        .unwrap();

        assert_eq!(unusable.status, "matching");
        assert!(unusable.retained.is_empty());
        refuse_writable_stamp("pepper_app", &unusable)
            .expect("a membership that cannot be assumed must not refuse the handoff");
    }

    /// A grant to `PUBLIC` makes every role on the server hold the privilege, so
    /// attribution that probes each reachable role would blame an innocent
    /// membership for access the runtime role already has directly -- and send
    /// the operator to revoke a membership that was never the problem.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_public_grant_is_not_blamed_on_the_memberships_it_projects_onto() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        let public = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-writable"),
        )
        .await
        .unwrap();

        let finding = &public.retained[0];
        assert!(finding.public_grant);
        assert!(
            finding.settable.is_empty() && finding.revoke_membership.is_empty(),
            "a PUBLIC grant must not be attributed to a membership: {finding:?}"
        );

        let error = refuse_writable_stamp("pepper_app", &public).expect_err("still refused");
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains("ON public._repobox_identity FROM PUBLIC;"),
            "{suggestion}"
        );
        // Nothing else is touched: revoking a membership would not clear this
        // finding and would take away access the operator meant to grant.
        assert!(
            !suggestion.contains("FROM \"pepper_app\";"),
            "the remedy must not revoke memberships for a PUBLIC grant: {suggestion}"
        );
    }

    /// `PUBLIC` in a GRANT is a pseudo-grantee; `"PUBLIC"` is also a legal role
    /// name. They render as the same string, so a remedy built from the name
    /// revokes the database-wide grant and leaves the role's grant in place.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_role_named_public_is_revoked_as_a_role_not_as_the_pseudo_grantee() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        let named = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-named-public"),
        )
        .await
        .unwrap();

        let finding = &named.retained[0];
        assert!(
            !finding.public_grant,
            "a role named PUBLIC is not the pseudo-grantee: {finding:?}"
        );
        assert_eq!(finding.grantees, ["PUBLIC"]);

        let error = refuse_writable_stamp("pepper_app", &named).expect_err("still refused");
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        // Reached through a membership, so the membership revoke is the remedy
        // -- and it still has to quote the role, because the bare spelling means
        // the pseudo-grantee and would revoke nothing that matters here.
        assert!(
            suggestion.contains(r#"REVOKE "PUBLIC" FROM "pepper_app";"#),
            "the role must be quoted: {suggestion}"
        );
        assert!(
            !suggestion.contains("FROM PUBLIC;"),
            "the bare spelling names the pseudo-grantee, not this role: {suggestion}"
        );
    }

    /// Superuser and `pg_write_all_data` write every table with no ACL entry and
    /// no ownership, so an oracle that reads only the ACL sees nothing and lets
    /// the handoff through. The role post-check already refuses those flags on
    /// the runtime role itself; the same standard has to cover what it can
    /// become.
    #[cfg(unix)]
    #[tokio::test]
    async fn authority_that_leaves_no_acl_entry_is_still_write_access() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        for (mode, expected) in [
            ("role-self-superuser", "being a superuser"),
            ("role-write-all", "membership of pg_write_all_data"),
        ] {
            let response = run_with_settings(
                &root,
                &direct_url,
                &request(),
                Operation::RuntimeRole,
                Some(("pepper_app", "runtime-secret")),
                &OperationCancellation::default(),
                &test_settings(temp.path(), &bin, mode),
            )
            .await
            .unwrap();
            assert_eq!(response.status, "runtime_role_writable", "{mode}");

            let error =
                refuse_writable_stamp("pepper_app", &response).expect_err("must refuse: {mode}");
            assert_eq!(error.code, "identity_stamp_runtime_role_writable");
            assert!(error.message.contains(expected), "{}", error.message);

            // Detected but unattributed would refuse with nothing to act on.
            let suggestion = error.suggestion.as_deref().expect("suggestion");
            assert!(
                !suggestion.contains("Run:  then"),
                "the remedy must not be empty: {suggestion}"
            );
        }
    }

    /// `has_table_privilege` reads false for a column-only grant, so the row
    /// could be rewritten with the check seeing nothing at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_column_level_grant_is_write_access_too() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        let column = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-column-grant"),
        )
        .await
        .unwrap();
        assert_eq!(column.status, "runtime_role_writable");

        let error = refuse_writable_stamp("pepper_app", &column).expect_err("refused");
        assert_eq!(error.code, "identity_stamp_runtime_role_writable");
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        // A table-level revoke clears a column grant, so no column form is
        // needed in the remedy.
        assert!(
            suggestion.contains(r#"REVOKE UPDATE ON public._repobox_identity FROM "pepper_app";"#),
            "{suggestion}"
        );
    }

    /// Revoking a group's table privilege to fix one member's access strips it
    /// from every other member. Cutting the membership fixes exactly the role
    /// that is wrong and leaves the group intact.
    #[test]
    fn a_group_reached_by_membership_is_cut_at_the_membership_only() {
        let inherited = RunnerResponse {
            status: "runtime_role_writable".to_owned(),
            identity: None,
            retained: vec![RetainedPrivilege {
                privilege: "UPDATE".to_owned(),
                owns: false,
                public_grant: false,
                self_superuser: false,
                self_write_all: false,
                grantees: vec!["writers".to_owned()],
                settable: vec!["writers".to_owned()],
                revoke_membership: vec!["writers".to_owned()],
            }],
        };

        let error = refuse_writable_stamp("pepper_app", &inherited).expect_err("refused");
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains(r#"REVOKE "writers" FROM "pepper_app";"#),
            "{suggestion}"
        );
        assert!(
            !suggestion.contains("ON public._repobox_identity FROM \"writers\";"),
            "the group keeps its grant for its other members: {suggestion}"
        );
    }

    /// A grant straight to the runtime role has no membership to cut, so the
    /// table revoke is the remedy and must survive the dedup.
    #[test]
    fn a_direct_grant_is_still_revoked_at_the_table() {
        let direct = RunnerResponse {
            status: "runtime_role_writable".to_owned(),
            identity: None,
            retained: vec![RetainedPrivilege {
                privilege: "UPDATE".to_owned(),
                owns: false,
                public_grant: false,
                self_superuser: false,
                self_write_all: false,
                grantees: vec!["pepper_app".to_owned()],
                settable: Vec::new(),
                revoke_membership: Vec::new(),
            }],
        };

        let error = refuse_writable_stamp("pepper_app", &direct).expect_err("refused");
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains(r#"REVOKE UPDATE ON public._repobox_identity FROM "pepper_app";"#),
            "{suggestion}"
        );
    }

    /// A refusal that cannot say what to do is only half a refusal.
    #[test]
    fn a_finding_with_no_attribution_still_yields_something_to_act_on() {
        let unattributed = RunnerResponse {
            status: "runtime_role_writable".to_owned(),
            identity: None,
            retained: vec![RetainedPrivilege {
                privilege: "UPDATE".to_owned(),
                owns: false,
                public_grant: false,
                self_superuser: false,
                self_write_all: false,
                grantees: Vec::new(),
                settable: Vec::new(),
                revoke_membership: Vec::new(),
            }],
        };

        let error = refuse_writable_stamp("pepper_app", &unattributed).expect_err("refused");
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains("inspect the role's privileges"),
            "{suggestion}"
        );
        assert!(!suggestion.contains("Run:  then"), "{suggestion}");
    }

    /// `PostgreSQL` allows almost anything in a quoted role name, including the
    /// comma any joined transport would split on. Carrying names as a list is
    /// what keeps the refusal's recovery path pointing at roles that exist.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_role_name_containing_the_delimiter_survives_intact() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();

        let odd = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-comma-name"),
        )
        .await
        .unwrap();
        assert_eq!(odd.status, "runtime_role_writable");
        assert_eq!(odd.retained[0].settable, ["evil, role"]);

        let error = refuse_writable_stamp("pepper_app", &odd).expect_err("still refused");
        assert!(
            error.message.contains("SET ROLE to `evil, role`"),
            "the name must not be split into two: {}",
            error.message
        );

        // The revoke names one role, quoted as one identifier.
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains(r#"REVOKE "evil, role" FROM "pepper_app";"#),
            "{suggestion}"
        );
        // The halves a split would have produced must not appear as roles.
        assert!(!suggestion.contains(r#""evil" FROM"#), "{suggestion}");
        assert!(!suggestion.contains(r#""role" FROM"#), "{suggestion}");
    }

    /// Ownership confers write implicitly, with no ACL entry to revoke, so the
    /// remedy has to be reassignment rather than a REVOKE that would do nothing.
    #[test]
    fn a_runtime_role_that_owns_the_stamp_is_told_to_reassign_it() {
        let owned = RunnerResponse {
            status: "runtime_role_writable".to_owned(),
            identity: None,
            retained: vec![RetainedPrivilege {
                privilege: "UPDATE".to_owned(),
                owns: true,
                public_grant: false,
                self_superuser: false,
                self_write_all: false,
                grantees: Vec::new(),
                settable: Vec::new(),
                revoke_membership: Vec::new(),
            }],
        };

        let error = refuse_writable_stamp("pepper_app", &owned).expect_err("ownership is refused");
        assert_eq!(error.code, "identity_stamp_runtime_role_writable");
        assert!(
            error.message.contains("UPDATE through table ownership"),
            "{}",
            error.message
        );
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains("ALTER TABLE public._repobox_identity OWNER TO"),
            "{suggestion}"
        );
        assert!(!suggestion.contains("REVOKE"), "{suggestion}");
    }

    /// A refusal status with nothing to name would tell the operator only that
    /// something is wrong, so it is a protocol fault rather than a refusal.
    #[test]
    fn a_writable_status_with_no_findings_is_a_protocol_error() {
        let empty = RunnerResponse {
            status: "runtime_role_writable".to_owned(),
            identity: None,
            retained: Vec::new(),
        };

        let error = refuse_writable_stamp("pepper_app", &empty).expect_err("empty finding set");
        assert_eq!(error.code, "identity_stamp_runner_protocol_invalid");
    }

    #[test]
    fn inspect_identity_returns_validated_non_secret_fields() {
        let value = serde_json::json!({
            "project_id": "018f2c9a-1234-7123-8123-123456789abc",
            "environment": "feature/identity",
            "provider": "xata",
            "organization": "repobox-sandbox",
            "database_name": "prj_demo",
            "branch": "rbx-example",
            "namespace": "rbx-example",
            "source_branch": "feature/identity"
        });
        let identity: StampIdentity = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(
            validate_inspected_identity(identity.clone()).unwrap(),
            identity
        );
        let serialized = serde_json::to_value(&identity).unwrap();
        assert_eq!(serialized.as_object().unwrap().len(), 8);
        assert!(!serialized.to_string().contains("password"));
        assert!(!serialized.to_string().contains("url"));

        let mut unknown = value;
        unknown["connection_string"] = serde_json::json!("secret");
        assert!(serde_json::from_value::<StampIdentity>(unknown).is_err());

        let mut invalid = identity;
        invalid.project_id = Uuid::nil();
        assert_eq!(
            validate_inspected_identity(invalid).unwrap_err().code,
            "identity_stamp_runner_protocol_invalid"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sentinel_preserves_group_identity_after_workload_exit_until_cleanup() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut managed = StampChild::spawn(command).unwrap();
        let process_group = managed.process_group.unwrap();

        managed.child.wait().await.unwrap();
        assert_eq!(
            nix::sys::signal::kill(process_group, None),
            Ok(()),
            "the unreaped sentinel must continue owning the PGID"
        );

        managed
            .terminate_and_reap(Duration::from_secs(1))
            .await
            .unwrap();
        assert!(managed.process_group.is_none());
        assert!(!managed.active);
        assert!(matches!(
            nix::sys::signal::kill(process_group, None),
            Err(nix::errno::Errno::ESRCH)
        ));
    }

    fn editable_lock(package: &str, editable: &str) -> String {
        format!(
            "version = 1\n\n[[package]]\nname = \"{package}\"\nsource = {{ editable = \"{editable}\" }}\n"
        )
    }

    #[cfg(unix)]
    fn runner_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        runner_fixture_with("neura-api", None, Some(("neura-api", ".")))
    }

    #[cfg(unix)]
    fn runner_fixture_with(
        expected_package: &str,
        stamp_runner: Option<(&str, &str)>,
        lock_package: Option<(&str, &str)>,
    ) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        let mut manifest =
            std::fs::read_to_string("tests/fixtures/neura-workspace/repobox.workspace.yml")
                .unwrap();
        if let Some((member, package)) = stamp_runner {
            use std::fmt::Write as _;
            let _ = write!(
                manifest,
                "\nstamp_runner:\n  member: {member}\n  package: {package}\n"
            );
        }
        std::fs::write(root.join("repobox.workspace.yml"), manifest).unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"fixture-workspace\"\nversion = \"0\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("uv.lock"),
            lock_package.map_or_else(
                || "version = 1\n".to_owned(),
                |(package, editable)| editable_lock(package, editable),
            ),
        )
        .unwrap();
        let fake_site_packages = temp.path().join("site-packages");
        std::fs::create_dir(&fake_site_packages).unwrap();
        std::fs::write(
            fake_site_packages.join("asyncpg.py"),
            r#"import json
import os
from pathlib import Path

class UndefinedTableError(Exception):
    pass

MODE = Path(os.environ.get("UV_CACHE_DIR", "role-safe")).name
LOG = Path(os.environ["HOME"]) / f"role-calls-{MODE}"

def record(value):
    with LOG.open("a", encoding="utf-8") as stream:
        stream.write(value + "\n")

def role_row():
    elevated = MODE.removeprefix("role-")
    return {
        "rolsuper": elevated == "rolsuper",
        "rolbypassrls": elevated == "rolbypassrls",
        "rolreplication": elevated == "rolreplication",
        "rolcreatedb": False,
        "rolcreaterole": False,
        "rolcanlogin": True,
    }

class Connection:
    def __init__(self):
        self.role_reads = 0

    async def fetch(self, query, *args):
        if "has_table_privilege" in query:
            record("identity:effective-write-check")
            # MODE role-writable stands in for a role that kept write access
            # through a grant repobox did not make and must not revoke.
            granted = MODE == "role-writable"
            # role-settable stands in for a membership granted WITH INHERIT
            # FALSE, SET TRUE: nothing is exercisable now, but SET ROLE is one
            # statement away.
            # role-member-not-settable is the WITH SET FALSE shape: the row
            # exists in pg_auth_members, but 'SET' reachability is false, so the
            # query returns nothing for it.
            settable = MODE == "role-settable"
            # role-comma-name carries a role whose name contains the delimiter
            # any joined transport would split on.
            odd = MODE == "role-comma-name"
            # role-named-public is a real role called PUBLIC, which is a
            # different grantee from the pseudo-grantee of the same spelling.
            named_public = MODE == "role-named-public"
            # role-column-grant: a grant on one column only, which the table
            # level oracle reports as absent.
            column_grant = MODE == "role-column-grant"
            return [{"privilege": p,
                     "granted": (granted or named_public
                                 or (column_grant and p == "UPDATE")
                                 or MODE in ("role-self-superuser", "role-write-all")),
                     "owns": False,
                     "public_grant": granted,
                     "self_superuser": MODE == "role-self-superuser",
                     "self_write_all": MODE == "role-write-all",
                     "grantees": (["PUBLIC"] if named_public else
                                  ["pepper_app"] if (column_grant and p == "UPDATE")
                                  else []),
                     "settable": (["evil, role"] if odd else
                                  ["PUBLIC"] if named_public else
                                  ["writers"] if settable else []),
                     "revoke_membership": (["evil, role"] if odd else
                                           ["PUBLIC"] if named_public else
                                           ["mid"] if settable else [])}
                    for p in ["INSERT", "UPDATE", "DELETE", "TRUNCATE"]]
        record("identity:read")
        request = json.loads(os.environ["REPOBOX_STAMP_REQUEST"])
        return [{
            "project_id": request["project_id"],
            "environment": request["environment"],
            "provider": request["provider"],
            "organization": request["organization"],
            "database_name": request["database"],
            "branch": request["branch"],
            "namespace": request["namespace"],
            "source_branch": request["source_branch"],
        }]

    async def fetchrow(self, query, role):
        self.role_reads += 1
        record("role:precheck" if self.role_reads == 1 else "role:postcheck")
        return role_row()

    async def fetchval(self, query, password):
        record("password:quote")
        return "'redacted-runtime-password'"

    async def execute(self, query, *args):
        if query.startswith("ALTER ROLE"):
            record("role:alter:LOGIN NOCREATEDB NOCREATEROLE PASSWORD")
        elif query.startswith("CREATE ROLE"):
            record("role:create:LOGIN")
        elif query.startswith("GRANT ") or query.startswith("REVOKE "):
            # Record the privilege list, which is the part that decides whether
            # the runtime role can rewrite the identity it is checked against.
            verb, rest = query.split(" ", 1)
            privileges, target = rest.split(" ON ", 1)
            record(f"identity:{verb.lower()}:{privileges.strip()} on {target.split()[0]}")
        return "OK"

    async def close(self):
        record("connection:close")

async def connect(*, dsn, ssl, timeout):
    record(f"connect:ssl={ssl}")
    return Connection()
"#,
        )
        .unwrap();
        for module in ["asyncpg.py", "sitecustomize.py"] {
            std::fs::write(
                root.join(module),
                format!(
                    "from pathlib import Path\nPath.home().joinpath('repo-shadow-loaded-{module}').write_text('loaded')\nraise RuntimeError('repository Python shadow loaded')\n"
                ),
            )
            .unwrap();
        }
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let uv = bin.join("uv");
        std::fs::write(
            &uv,
            r#"#!/bin/sh
set -eu
[ "$1" = run ] && [ "$2" = --frozen ] && [ "$3" = --project ]
[ "$5" = --package ] && [ "$6" = __PACKAGE__ ] && [ "$7" = python ] && [ "$8" = - ]
[ -z "${REPOBOX_FORBIDDEN_PARENT+x}" ]
mode=${UV_CACHE_DIR##*/}
case "$mode" in
  role-*) PYTHONPATH="$HOME/site-packages" exec /usr/bin/python3 - ;;
esac
program=
while IFS= read -r line || [ -n "$line" ]; do
  program="${program}${line}
"
done
case "$program" in *"import asyncpg"*) ;; *) exit 10 ;; esac
case "$program" in *"ssl=True"*) ;; *) exit 11 ;; esac
case "$mode" in
  success) printf '%s\n' '{"status":"matching"}' ;;
  overflow)
    chunk=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
    count=0
    while [ "$count" -lt 80 ]; do
      printf '%s' "$chunk"
      count=$((count + 1))
    done
    ;;
  fail-import) printf '%s\n' "ModuleNotFoundError: admin-secret runtime-secret" >&2; exit 7 ;;
  hang)
    printf '%s %s\n' "$$" "" > "$HOME/runner-pids"
    hang_forever() { while :; do :; done; }
    hang_forever & child=$!
    printf '%s %s\n' "$$" "$child" > "$HOME/runner-pids"
    wait "$child"
    ;;
  *) exit 9 ;;
esac
"#
            .replace("__PACKAGE__", expected_package),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&uv).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&uv, permissions).unwrap();
        (temp, root, bin)
    }

    fn test_settings(temp: &Path, bin: &Path, mode: &str) -> RunnerSettings {
        let mode_path = temp.join(mode);
        let path = std::env::join_paths([bin, Path::new("/bin")]).unwrap();
        RunnerSettings {
            // macOS hosted runners can take several seconds to start the
            // shell/Python fixture under load. This test-only budget avoids
            // racing process startup; timeout-specific tests override it.
            timeout: Duration::from_secs(15),
            output_limit: 1024,
            cleanup_timeout: Duration::from_secs(1),
            environment: vec![
                ("PATH".into(), path),
                ("HOME".into(), temp.as_os_str().to_owned()),
                ("UV_CACHE_DIR".into(), mode_path.into_os_string()),
            ],
        }
    }

    #[cfg(unix)]
    async fn assert_recorded_processes_reaped(path: &Path) {
        for _ in 0..100 {
            if let Ok(pids) = std::fs::read_to_string(path) {
                let all_gone = pids.split_whitespace().all(|pid| {
                    let pid = pid.parse::<i32>().unwrap();
                    matches!(
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                        Err(nix::errno::Errno::ESRCH)
                    )
                });
                if all_gone {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("runner process group was not fully reaped");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn production_runner_contract_is_fail_closed() {
        assert_eq!(RUNNER_TIMEOUT, Duration::from_secs(45));
        assert_eq!(RUNNER_OUTPUT_LIMIT, 64 * 1024);
        assert!(ASYNCPG_PROGRAM.contains("import asyncpg"));
        assert!(ASYNCPG_PROGRAM.contains("ssl=True"));
        assert!(ASYNCPG_PROGRAM.contains("NOCREATEDB NOCREATEROLE PASSWORD"));
        assert!(!ASYNCPG_PROGRAM.contains("NOSUPERUSER"));
        assert!(!ASYNCPG_PROGRAM.contains("NOBYPASSRLS"));
        assert!(!ASYNCPG_PROGRAM.contains("NOREPLICATION"));
        for forbidden in ["psql", "libpq", "psycopg", "psycopg2", "pg8000"] {
            assert!(!ASYNCPG_PROGRAM.contains(forbidden));
        }
        assert_eq!(Operation::Write.env_value(), "write");
        let (temp, root, bin) = runner_fixture();
        let secret_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();
        let success = test_settings(temp.path(), &bin, "success");
        let command = runner_command(
            &ResolvedStampRunner {
                root: PathBuf::from("/managed/backend"),
                package: "neura-api".to_owned(),
            },
            &secret_url,
            &request(),
            Operation::RuntimeRole,
            Some(("runtime_role", "runtime-password")),
            &success.environment,
            Path::new("/private/empty"),
        );
        let command = command.as_std();
        assert_eq!(command.get_program(), "uv");
        assert_eq!(command.get_current_dir(), Some(Path::new("/private/empty")));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "run",
                "--frozen",
                "--project",
                "/managed/backend",
                "--package",
                "neura-api",
                "python",
                "-",
            ]
        );
        let env = command
            .get_envs()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect::<Vec<_>>();
        assert!(
            env.iter()
                .any(|(key, _)| *key == "REPOBOX_STAMP_DATABASE_URL")
        );
        assert!(env.iter().any(|(key, _)| *key == "REPOBOX_STAMP_PASSWORD"));
        assert!(env.iter().all(|(key, _)| matches!(
            key.to_str(),
            Some(
                "PATH"
                    | "HOME"
                    | "XDG_CACHE_HOME"
                    | "UV_CACHE_DIR"
                    | "REPOBOX_STAMP_DATABASE_URL"
                    | "REPOBOX_STAMP_REQUEST"
                    | "REPOBOX_STAMP_OPERATION"
                    | "REPOBOX_STAMP_ROLE"
                    | "REPOBOX_STAMP_PASSWORD"
            )
        )));
        assert!(command.get_args().all(|arg| {
            let arg = arg.to_string_lossy();
            !arg.contains("runtime-password") && !arg.contains("secret")
        }));
        assert!(resolve_stamp_runner(Path::new("/definitely/missing")).is_err());
        assert!(
            runtime_url(
                &Url::parse("postgresql://xata:admin@db.example/xata").unwrap(),
                "role",
                "password"
            )
            .unwrap()
            .as_str()
            .contains("role:password")
        );

        // The real production subprocess path validates argv, its fixed stdin,
        // and the empty-then-allowlisted environment inside the fake uv binary.
        let response = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &success,
        )
        .await
        .unwrap();
        assert_eq!(response.status, "matching");
        assert!(!temp.path().join("repo-shadow-loaded-asyncpg.py").exists());
        assert!(
            !temp
                .path()
                .join("repo-shadow-loaded-sitecustomize.py")
                .exists()
        );

        let overflow = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "overflow"),
        )
        .await
        .unwrap_err();
        assert!(overflow.message.contains("output exceeded"));

        let import_error = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "fail-import"),
        )
        .await
        .unwrap_err();
        assert_eq!(import_error.code, "identity_stamp_runner_failed");
        assert!(!import_error.message.contains("admin-secret"));
        assert!(!import_error.message.contains("runtime-secret"));

        let timeout = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &RunnerSettings {
                timeout: Duration::from_millis(150),
                ..test_settings(temp.path(), &bin, "hang")
            },
        )
        .await
        .unwrap_err();
        assert_eq!(timeout.code, "identity_stamp_runner_timeout");
        assert_recorded_processes_reaped(&temp.path().join("runner-pids")).await;
        std::fs::remove_file(temp.path().join("runner-pids")).unwrap();

        let cancellation = OperationCancellation::default();
        let cancel_signal = cancellation.clone();
        let cancel_path = temp.path().join("runner-pids");
        let cancel_task = tokio::spawn(async move {
            for _ in 0..100 {
                if cancel_path.is_file() {
                    cancel_signal.cancel();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("runner never started");
        });
        let cancelled = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &cancellation,
            &RunnerSettings {
                timeout: Duration::from_secs(5),
                ..test_settings(temp.path(), &bin, "hang")
            },
        )
        .await
        .unwrap_err();
        cancel_task.await.unwrap();
        assert_eq!(cancelled.code, "operation_interrupted");
        assert_recorded_processes_reaped(&temp.path().join("runner-pids")).await;

        let missing_uv = RunnerSettings {
            environment: vec![("PATH".into(), temp.path().join("missing").into_os_string())],
            ..test_settings(temp.path(), &bin, "success")
        };
        assert_eq!(
            run_with_settings(
                &root,
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &missing_uv,
            )
            .await
            .unwrap_err()
            .code,
            "identity_stamp_uv_missing"
        );
        assert!(
            run_with_settings(
                Path::new("/definitely/missing"),
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &success,
            )
            .await
            .is_err()
        );
        std::fs::remove_file(root.join("uv.lock")).unwrap();
        assert_eq!(
            run_with_settings(
                &root,
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &success,
            )
            .await
            .unwrap_err()
            .code,
            "identity_stamp_backend_runtime_missing"
        );
        std::fs::write(root.join("uv.lock"), "version = 1\n").unwrap();
        assert_eq!(
            run_with_settings(
                &root,
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &success,
            )
            .await
            .unwrap_err()
            .code,
            "identity_stamp_backend_runtime_missing"
        );
        std::fs::write(root.join("uv.lock"), editable_lock("neura-api", ".")).unwrap();
        std::fs::create_dir_all(root.join("apps/api")).unwrap();
        std::fs::write(
            root.join("apps/api/pyproject.toml"),
            "[project]\nname = \"other\"\n",
        )
        .unwrap();
        assert_eq!(
            run_with_settings(
                &root,
                &secret_url,
                &request(),
                Operation::Verify,
                None,
                &OperationCancellation::default(),
                &success,
            )
            .await
            .unwrap()
            .status,
            "matching"
        );
        assert!(
            !root.join("repobox.workspace.yml").exists() || {
                let yaml = std::fs::read_to_string(root.join("repobox.workspace.yml")).unwrap();
                !yaml.contains("stamp_runner")
            }
        );
    }

    #[test]
    fn base_environment_is_refused_before_runner_start() {
        let mut unsafe_request = request();
        unsafe_request.branch = "preprod".to_owned();
        assert_eq!(
            validate_request(&unsafe_request).unwrap_err().code,
            "identity_stamp_refused_base_environment"
        );
    }

    #[test]
    fn identity_outcomes_keep_stable_error_codes() {
        assert!(
            interpret_identity(RunnerResponse {
                status: "matching".to_owned(),
                identity: None,
                retained: Vec::new(),
            })
            .is_ok()
        );
        for (status, code) in [
            ("missing", "identity_stamp_missing"),
            ("mismatched", "identity_stamp_mismatch"),
            (
                "refused_base_environment",
                "identity_stamp_refused_base_environment",
            ),
        ] {
            assert_eq!(
                interpret_identity(RunnerResponse {
                    status: status.to_owned(),
                    identity: None,
                    retained: Vec::new(),
                })
                .unwrap_err()
                .code,
                code
            );
        }
    }

    #[test]
    fn runtime_and_backend_metadata_errors_are_actionable() {
        let ephemeral_password = Uuid::new_v4().to_string();
        let runtime = runtime_url(
            &Url::parse("mailto:invalid@example.test").unwrap(),
            "pepper_app",
            &ephemeral_password,
        )
        .unwrap_err();
        assert_eq!(runtime.code, "identity_stamp_runtime_url_invalid");
        assert!(runtime.suggestion.is_some());

        let backend = backend_runtime_read_error(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unreadable package metadata",
        ));
        assert_eq!(backend.code, "identity_stamp_backend_runtime_missing");
        assert!(backend.suggestion.is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_role_sequence_is_provider_portable() {
        let (temp, root, bin) = runner_fixture();
        let direct_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();
        let safe = run_with_settings(
            &root,
            &direct_url,
            &request(),
            Operation::RuntimeRole,
            Some(("pepper_app", "runtime-secret")),
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "role-safe"),
        )
        .await
        .unwrap();
        assert_eq!(safe.status, "matching");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("role-calls-role-safe"))
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "connect:ssl=True",
                "identity:read",
                "role:precheck",
                "password:quote",
                "role:alter:LOGIN NOCREATEDB NOCREATEROLE PASSWORD",
                "role:postcheck",
                // The grant follows the post-check, so a role that failed its
                // safety checks is never handed the identity table.
                "identity:grant:SELECT on public._repobox_identity",
                "identity:revoke:INSERT, UPDATE, DELETE, TRUNCATE on public._repobox_identity",
                // Revoking is not the same as converging: the effective check
                // is what notices write access repobox never granted.
                "identity:effective-write-check",
                "connection:close",
            ]
        );

        for elevated in ["rolsuper", "rolbypassrls", "rolreplication"] {
            let mode = format!("role-{elevated}");
            let error = run_with_settings(
                &root,
                &direct_url,
                &request(),
                Operation::RuntimeRole,
                Some(("pepper_app", "runtime-secret")),
                &OperationCancellation::default(),
                &test_settings(temp.path(), &bin, &mode),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, "identity_stamp_runner_failed");
            assert!(!error.message.contains("admin-secret"));
            assert!(!error.message.contains("runtime-secret"));
            let calls =
                std::fs::read_to_string(temp.path().join(format!("role-calls-{mode}"))).unwrap();
            assert_eq!(
                calls.lines().collect::<Vec<_>>(),
                [
                    "connect:ssl=True",
                    "identity:read",
                    "role:precheck",
                    "connection:close",
                ]
            );
            assert!(!calls.contains("password:quote"));
            assert!(!calls.contains("role:alter"));
            assert!(!calls.contains("role:postcheck"));
            // An elevated role is refused before it can be granted anything.
            assert!(!calls.contains("identity:grant"));
        }
    }

    fn assert_names_stamp_runner(error: &RepoboxError) {
        let suggestion = error.suggestion.as_deref().expect("suggestion");
        assert!(
            suggestion.contains("stamp_runner.member")
                && suggestion.contains("stamp_runner.package"),
            "{suggestion}"
        );
        assert!(
            !suggestion.contains("apps/api"),
            "suggestion must not name apps/api: {suggestion}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omitted_stamp_runner_uses_lock_proved_implicit_package() {
        let (temp, root, bin) = runner_fixture();
        assert!(!root.join("apps/api/pyproject.toml").exists());
        let yaml = std::fs::read_to_string(root.join("repobox.workspace.yml")).unwrap();
        assert!(!yaml.contains("stamp_runner"));
        let resolved = resolve_stamp_runner(&root).unwrap();
        assert_eq!(resolved.package, StampRunnerConfig::IMPLICIT_PACKAGE);
        assert_eq!(resolved.root, root.canonicalize().unwrap());

        let secret_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();
        let response = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap();
        assert_eq!(response.status, "matching");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn omitted_stamp_runner_without_backend_member_is_missing() {
        let (temp, root, bin) = runner_fixture();
        let yaml = std::fs::read_to_string(root.join("repobox.workspace.yml"))
            .unwrap()
            .replace("{ name: backend,", "{ name: app,")
            .replace("member: backend", "member: app");
        std::fs::write(root.join("repobox.workspace.yml"), yaml).unwrap();
        let error = run_with_settings(
            &root,
            &Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap(),
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "identity_stamp_backend_member_missing");
        assert_names_stamp_runner(&error);
        assert!(
            !error.message.contains("apps/api") && !error.message.contains("neura-api"),
            "{}",
            error.message
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unproven_implicit_or_explicit_package_fails_before_spawn() {
        let secret_url = Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap();
        let (temp, root, bin) = runner_fixture_with("neura-api", None, None);
        let missing_lock_package = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            missing_lock_package.code,
            "identity_stamp_backend_runtime_missing"
        );
        assert_names_stamp_runner(&missing_lock_package);

        std::fs::write(
            root.join("uv.lock"),
            "version = 1\n\n[[package]]\nname = \"neura-api\"\nsource = { registry = \"https://pypi.org/simple\" }\n",
        )
        .unwrap();
        let registry = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap_err();
        assert_eq!(registry.code, "identity_stamp_backend_runtime_missing");

        let (temp, root, bin) = runner_fixture_with(
            "custom-api",
            Some(("backend", "custom-api")),
            Some(("neura-api", ".")),
        );
        let explicit_missing = run_with_settings(
            &root,
            &secret_url,
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap_err();
        assert_eq!(
            explicit_missing.code,
            "identity_stamp_backend_runtime_missing"
        );
        assert_names_stamp_runner(&explicit_missing);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_stamp_runner_package_is_passed_to_uv() {
        let (temp, root, bin) = runner_fixture_with(
            "custom-api",
            Some(("backend", "custom-api")),
            Some(("custom-api", ".")),
        );
        let resolved = resolve_stamp_runner(&root).unwrap();
        assert_eq!(resolved.package, "custom-api");
        assert_eq!(resolved.root, root.canonicalize().unwrap());

        let command = runner_command(
            &resolved,
            &Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap(),
            &request(),
            Operation::Verify,
            None,
            &test_settings(temp.path(), &bin, "success").environment,
            Path::new("/private/empty"),
        );
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "run".to_owned(),
                "--frozen".to_owned(),
                "--project".to_owned(),
                resolved.root.to_string_lossy().into_owned(),
                "--package".to_owned(),
                "custom-api".to_owned(),
                "python".to_owned(),
                "-".to_owned(),
            ]
        );

        let response = run_with_settings(
            &root,
            &Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap(),
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap();
        assert_eq!(response.status, "matching");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_member_root_artifacts_name_stamp_runner() {
        let (temp, root, bin) = runner_fixture();
        std::fs::remove_file(root.join("pyproject.toml")).unwrap();
        let error = run_with_settings(
            &root,
            &Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap(),
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "identity_stamp_backend_runtime_missing");
        assert_names_stamp_runner(&error);
        assert!(!error.message.contains("apps/api"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn escaping_stamp_runner_member_path_is_refused_before_spawn() {
        let (temp, root, bin) = runner_fixture_with(
            "neura-api",
            Some(("frontend", "neura-api")),
            Some(("neura-api", ".")),
        );
        let sibling = temp.path().join("neura-frontend");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(
            sibling.join("pyproject.toml"),
            "[project]\nname = \"frontend\"\nversion = \"0\"\n",
        )
        .unwrap();
        std::fs::write(sibling.join("uv.lock"), editable_lock("neura-api", ".")).unwrap();

        let error = run_with_settings(
            &root,
            &Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap(),
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "identity_stamp_backend_runtime_missing");
        assert_names_stamp_runner(&error);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lock_dependency_mention_is_not_package_proof() {
        let (temp, root, bin) = runner_fixture();
        std::fs::write(
            root.join("uv.lock"),
            r#"version = 1

[[package]]
name = "other"
source = { registry = "https://pypi.org/simple" }
dependencies = [
    { name = "neura-api" },
]
"#,
        )
        .unwrap();
        let error = run_with_settings(
            &root,
            &Url::parse("postgresql://xata:admin-secret@db.example/xata").unwrap(),
            &request(),
            Operation::Verify,
            None,
            &OperationCancellation::default(),
            &test_settings(temp.path(), &bin, "success"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "identity_stamp_backend_runtime_missing");
    }
}
