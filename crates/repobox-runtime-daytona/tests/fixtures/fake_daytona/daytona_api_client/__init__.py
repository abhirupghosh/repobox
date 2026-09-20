"""The generated client package, faked for the org-id and quota paths.

The org id is the eighth baked assertion. Under API-key auth
`list_organizations`, `get_organization` and `get_authenticated_user` all
return 401, and the generated `ApiKeyList` model has **no** `organization_id`
field — the value arrives in `additional_properties` under the wire name
`organizationId`. A sidecar that reads the snake_case attribute gets `None`, so
this fake makes that failure loud rather than letting a quota preflight report
`quota: null` forever.
"""
from __future__ import annotations

import os

from daytona import DaytonaError


class _ApiKey:
    # The real model has no such field; reading it yields None.
    organization_id = None

    def __init__(self):
        self.additional_properties = {
            "organizationId": os.environ.get("DAYTONA_FAKE_ORG", "org_fake")
        }


class ApiKeysApi:
    def __init__(self, api_client=None):
        self._api_client = api_client

    def get_current_api_key(self):
        if os.environ.get("DAYTONA_FAKE_API_KEY_401") == "1":
            raise DaytonaError("unauthorized", status_code=401)
        return _ApiKey()


class _RegionUsage:
    def __init__(self, **kwargs):
        for name, value in kwargs.items():
            setattr(self, name, value)


class _UsageOverview:
    def __init__(self, regions):
        self.region_usage = regions


def _number(name, default):
    raw = os.environ.get(name)
    if raw is None or raw == "":
        return default
    if raw == "null":
        return None
    return float(raw)


class OrganizationsApi:
    def __init__(self, api_client=None):
        self._api_client = api_client

    def get_organization_usage_overview(self, org_id):
        if os.environ.get("DAYTONA_FAKE_USAGE_FAIL") == "1":
            raise DaytonaError("upstream", status_code=502)
        return _UsageOverview(
            [
                _RegionUsage(
                    region_id=os.environ.get("DAYTONA_FAKE_REGION", "us"),
                    sandbox_class="container",
                    total_cpu_quota=_number("DAYTONA_FAKE_CPU_TOTAL", 250),
                    current_cpu_usage=_number("DAYTONA_FAKE_CPU_USED", 0),
                    total_memory_quota=_number("DAYTONA_FAKE_MEM_TOTAL", 500),
                    current_memory_usage=_number("DAYTONA_FAKE_MEM_USED", 0),
                    total_disk_quota=_number("DAYTONA_FAKE_DISK_TOTAL", 2000),
                    current_disk_usage=_number("DAYTONA_FAKE_DISK_USED", 0),
                    max_cpu_per_sandbox=_number("DAYTONA_FAKE_MAX_CPU", None),
                    max_memory_per_sandbox=_number("DAYTONA_FAKE_MAX_MEM", None),
                    # `null` by default, exactly as the live account reports it
                    # for `sandbox_class=container` — and a 20 GiB build is
                    # still refused 400. Null means "not reported".
                    max_disk_per_sandbox=_number("DAYTONA_FAKE_MAX_DISK", None),
                    max_disk_per_non_ephemeral_sandbox=_number(
                        "DAYTONA_FAKE_MAX_DISK_NON_EPHEMERAL", None
                    ),
                )
            ]
        )

    def list_organizations(self):
        raise DaytonaError("unauthorized", status_code=401)

    def get_organization(self, _org_id):
        raise DaytonaError("unauthorized", status_code=401)

    def get_authenticated_user(self):
        raise DaytonaError("unauthorized", status_code=401)
