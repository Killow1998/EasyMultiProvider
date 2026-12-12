from urllib.parse import quote

from peer import RpcError

EFFORTS = {"none", "minimal", "low", "medium", "high", "xhigh", "max"}
WHITESPACE = "\t\n\v\f\r \x85\xa0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"
HEADER_SAFE = "".join(chr(byte) for byte in range(32, 127) if byte != 37)


def route_name(name):
    return "aero/" + name


def encoded(route):
    return quote(route, safe=HEADER_SAFE)


def normalize(raw, previous):
    if not isinstance(raw, list):
        raise RpcError(400, "aero_profiles must be a list")
    old = {profile["id"]: profile for profile in previous}
    ids = set()
    names = set()
    profiles = []
    for profile in raw:
        if not isinstance(profile, dict):
            raise RpcError(400, "Invalid aero profile ID")
        identifier = profile.get("id")
        if not isinstance(identifier, str) or not identifier.startswith("aero/") or not 5 < len(identifier.encode()) <= 128:
            raise RpcError(400, "Invalid aero profile ID")
        raw_name = profile.get("name")
        name = raw_name.strip(WHITESPACE) if isinstance(raw_name, str) else ""
        if not name or len(name.encode()) > 128 or "/" in name or any(ord(ch) < 32 or 127 <= ord(ch) < 160 for ch in name):
            raise RpcError(400, "aero.invalid_name")
        if identifier in ids or name in names:
            raise RpcError(400, "aero.duplicate_name")
        ids.add(identifier)
        names.add(name)
        entry = {"id": identifier, "name": name}
        for role in ("planner", "executor"):
            choice = profile.get(role)
            model = choice.get("model") if isinstance(choice, dict) else None
            if not isinstance(model, str) or not model or model.startswith("aero/"):
                raise RpcError(400, "aero.choose_models")
            entry[role] = {"model": model}
            if "effort" in choice:
                effort = choice["effort"]
                if not isinstance(effort, str) or effort not in EFFORTS:
                    raise RpcError(400, "aero.invalid_effort")
                entry[role]["effort"] = effort
        existing = old.get(identifier)
        if existing is None:
            routes = profile.get("route_names", [])
        else:
            routes = list(existing["route_names"])
            if existing["name"] != raw_name:
                routes.append(route_name(existing["name"]))
        if not isinstance(routes, list):
            raise RpcError(400, "aero route_names must be a list")
        for route in routes:
            if not isinstance(route, str) or not route.startswith("aero/") or len(route.encode()) > 256:
                raise RpcError(400, "Invalid aero retained route")
        entry["route_names"] = list(dict.fromkeys(routes))
        profiles.append(entry)
    return profiles


def name_owners(profiles, forms=lambda route: (route, encoded(route))):
    owners = {}
    for profile in profiles:
        for route in [route_name(profile["name"]), *profile["route_names"]]:
            for name in forms(route):
                owners.setdefault(name, set()).add(profile["id"])
    return owners


def settings_normalize(params, _cancelled, _peer):
    profiles = normalize(params["proposed"], params["before"])
    # Raw names stay unique as Core persists them; only an encoded-name
    # ambiguity already present before this save is tolerated.
    if any(len(owners) > 1 for owners in name_owners(profiles, lambda route: (route,)).values()):
        raise RpcError(400, "aero.duplicate_name")
    previous = name_owners(params["before"])
    for name, owners in name_owners(profiles).items():
        if len(owners) > 1 and not owners <= previous.get(name, set()):
            raise RpcError(400, "aero.duplicate_name")
    return {"value": profiles}


def project(params, _cancelled, _peer):
    source = params["input"]
    models = {model["id"]: model for model in source.get("sources", [])}
    additions = []
    for profile in source["own_settings"] or []:
        route = route_name(profile["name"])
        aliases = list(dict.fromkeys(
            alias
            for name in [route, *profile["route_names"]]
            for alias in (name, encoded(name))
            if alias != route
        ))
        source_ids = [profile[role]["model"] for role in ("planner", "executor")]
        roles = [models.get(identifier) for identifier in source_ids]
        model = pair_model(profile["name"], *roles) if all(role is not None for role in roles) else None
        management = None
        if model is not None:
            management = {
                "display_name": model["display_name"],
                "context_window": model["context_window"],
            }
        identifier = profile["id"]
        additions.append({
            "id": route, "owner": "aero", "model": model,
            "family_id": identifier, "source_ids": source_ids,
            "aliases": aliases, "backend_route_id": identifier, "management": management,
        })
    return {"status": "claimed", "value": {"hide": [], "add": additions}}


def minimum_window(windows):
    return min((value for value in windows if type(value) is int and value >= 0), default=128000)


def pair_model(name, planner, executor):
    window = minimum_window(model.get("context_window") for model in (planner, executor))
    planner_modalities = planner.get("input_modalities")
    executor_modalities = executor.get("input_modalities")
    modalities = [
        modality for modality in (planner_modalities if isinstance(planner_modalities, list) else ["text"])
        if modality in (executor_modalities if isinstance(executor_modalities, list) else ["text"])
    ]
    return {
        "display_name": f"aero · {name}",
        "description": "Orchestrator and executor through aero",
        "visibility": "list",
        "supported_in_api": True,
        "default_reasoning_level": None,
        "supported_reasoning_levels": [],
        "supports_reasoning_effort_updates": False,
        "supports_reasoning_summaries": False,
        "supports_reasoning_summary_parameter": False,
        "prefer_websockets": True,
        "use_responses_lite": False,
        "context_window": window,
        "max_context_window": window,
        "auto_compact_token_limit": None,
        "input_modalities": modalities,
        "service_tiers": [],
        "additional_speed_tiers": [],
        "upgrade": None,
        "availability_nux": None,
    }
