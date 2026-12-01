#!/usr/bin/env python3
"""Build a dated Semon pricing seed from an offline models.dev Git checkout."""

import argparse
from datetime import datetime, timedelta, timezone
import json
import math
import os
from pathlib import Path
import re
import subprocess
import tomllib


PROVIDERS = ("anthropic", "openai", "google")
UPSTREAM = "https://github.com/anomalyco/models.dev/blob"
MODEL_PATH = re.compile(r"providers/(anthropic|openai|google)/models/([a-zA-Z0-9_./-]+)\.toml")
EPOCH = datetime(1970, 1, 1, tzinfo=timezone.utc)
V1 = "models_dev"
V2 = "models_dev_v2"


def table(value):
    if not isinstance(value, dict):
        raise ValueError("expected a TOML table")
    return value


def child(parent, name):
    return table(parent.get(name, {}))


def entries(parent, name):
    values = parent.get(name, [])
    if not isinstance(values, list):
        raise ValueError(f"{name}: expected an array of tables")
    return [table(value) for value in values]


def number(value, field):
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
        raise ValueError(f"{field}: expected a finite nonnegative rate")
    return value


def threshold(value):
    if type(value) is not int or not 0 < value <= 2**53 - 1:
        raise ValueError("invalid context threshold")
    return value


def v1_rates(cost, provider):
    rates = {key: (number(cost[key], key), V1)
             for key in ("input", "output", "cache_read") if key in cost}
    if provider == "anthropic":
        # The source field names differ from the serialized Rust Kind variants.
        for field, kind in (("cache_write_5m", "cache_write5m"),
                            ("cache_write5m", "cache_write5m"),
                            ("cache_write_1h", "cache_write1h")):
            if field in cost:
                rates.setdefault(kind, (number(cost[field], field), V1))
    return rates


def v1_cost(cost, provider):
    base = v1_rates(cost, provider)
    legacy = v1_rates(child(cost, "context_over_200k"), provider)
    tier = (200_000, legacy) if "context_over_200k" in cost else None
    context = []
    for entry in entries(cost, "tiers"):
        metadata = child(entry, "tier")
        if metadata.get("type") == "context":
            context.append((threshold(metadata.get("size")), v1_rates(entry, provider)))
    if len(context) > 1:
        raise ValueError("multiple context tiers unsupported")
    return base, context[0] if context else tier


def v2_cache(input_cost, ttl):
    cache = child(input_cost, "cache")
    rates = {}
    if "read" in cache:
        rates["cache_read"] = (number(cache["read"], "text.input.cache.read"), V1)
    write = cache.get("write")
    if ttl and isinstance(write, dict):
        for key in ("5m", "1h"):
            if key in write:
                rates[f"cache_write{key}"] = (number(write[key], f"cache.write.{key}"), V2)
    return rates


def v2_cost(cost, provider):
    text = child(cost, "text")
    output_cost = child(text, "output")
    input_cost = child(text, "input")
    if "output" not in text or any(
        c.get("unit", "token") != "token" for c in (input_cost, output_cost)
    ):
        # The v1 catalog excludes media-only and non-token prices.
        return {}, None
    ttl = provider == "anthropic"
    base = {
        "input": (number(input_cost.get("price"), "text.input.price"), V1),
        "output": (number(output_cost.get("price"), "text.output.price"), V1),
        **v2_cache(input_cost, ttl),
    }

    # The v2-to-v1 translator starts each context tier with standard input
    # and output rates before overlaying the context-only fields.
    tiers = {}
    for kind, channel in (("input", input_cost), ("output", output_cost)):
        for override in entries(channel, "overrides"):
            when = child(override, "when")
            if set(when) != {"context"}:
                continue
            context = child(when, "context")
            size = threshold(context.get("gt", context.get("gte")))
            tier = tiers.setdefault(size, {key: base[key] for key in ("input", "output")})
            if "price" in override:
                tier[kind] = (number(override["price"], f"text.{kind}.overrides.price"), V1)
            if kind == "input":
                tier.update(v2_cache(override, ttl))
    if len(tiers) > 1:
        raise ValueError("multiple context tiers unsupported")
    return base, next(iter(tiers.items()), None)


FACTOR_PATHS = {
    "input": ("text", "input", "price"),
    "output": ("text", "output", "price"),
    "cache_read": ("text", "input", "cache", "read"),
}


def factor_at(factor, path):
    for key in path:
        if not isinstance(factor, dict):
            break
        factor = factor.get(key, 1)
    return number(factor, "fast mode multiplier")


def v2_fast(cost, mode, base):
    if "cost" in mode:
        explicit, _ = v2_cost(child(mode, "cost"), "")
        return explicit
    tier = mode.get("service_tier", "fast")
    for multiplier in entries(cost, "multipliers"):
        if multiplier.get("when") == {"service_tier": {"equals": tier}}:
            factor = multiplier.get("factor")
            rates = {}
            for key, (amount, _) in base.items():
                if key in FACTOR_PATHS:
                    scaled = number(amount * factor_at(factor, FACTOR_PATHS[key]) * 1e10, key)
                    # Match models.dev's Math.round for nonnegative amounts.
                    whole = math.floor(scaled)
                    rates[key] = ((whole + (scaled - whole >= 0.5)) / 1e10, V1)
            return rates
    return {}


def selectors(base, tier, fast):
    rates = {(fast, None, key): value for key, value in base.items()}
    if tier is not None:
        size, categories = tier
        rates[(fast, size, "boundary")] = (size, V1)
        rates.update({(fast, size, key): value for key, value in categories.items()})
    return rates


def model_rates(model, provider):
    if "cost" not in model:
        return {}
    cost = child(model, "cost")
    schema = model.get("schema", 1)
    if schema == 1:
        base, tier = v1_cost(cost, provider)
    elif schema == 2:
        base, tier = v2_cost(cost, provider)
    else:
        raise ValueError(f"unsupported models.dev schema {schema}")

    result = selectors(base, tier, False)
    modes = child(child(model, "experimental"), "modes")
    if provider != "google" and "fast" in modes:
        mode = child(modes, "fast")
        if schema == 2:
            # Upstream strips tiers from the generated v1 fast table.
            # Semon applies the v2 TTL supplement only to standard mode.
            fast, fast_tier = v2_fast(cost, mode, base), None
        else:
            fast, fast_tier = v1_cost(child(mode, "cost"), provider)
        result.update(selectors(fast, fast_tier, True))
    return result


def git(repo, *args):
    return subprocess.run(
        ["git", "--no-replace-objects", "-C", str(repo), *args],
        check=True, stdout=subprocess.PIPE, env={**os.environ, "GIT_ALLOW_PROTOCOL": ""},
    ).stdout


def commits(repo, paths):
    if git(repo, "rev-parse", "--is-shallow-repository").strip() != b"false":
        raise ValueError("a complete models.dev checkout is required")
    # Date the state published on the catalog branch, including the net
    # changes introduced by a merge.
    log = git(repo, "log", "--reverse", "--first-parent", "--full-history",
              "--diff-merges=first-parent", "--no-renames", "--no-ext-diff",
              "--format=%x00%H%x00%ct", "--name-status", "-z", "HEAD", "--", *paths)
    fields = iter(log.split(b"\0"))
    for field in fields:
        if not field:
            commit = next(fields, b"")
            if not commit:
                break
            sha = commit.decode("ascii")
            at = int(next(fields)) * 1000
        else:
            status = field.strip()
            path = next(fields).decode("utf-8")
            if status not in (b"A", b"M", b"D", b"T"):
                raise ValueError(f"{sha}:{path}: unexpected Git change {status!r}")
            match = MODEL_PATH.fullmatch(path)
            if match:
                yield sha, at, path, match.groups(), status == b"D"


def seed(repo, until, models=()):
    paths = [f":(glob)providers/{p}/models/**/*.toml" for p in PROVIDERS]
    if models:
        paths = []
        for name in models:
            provider, _, model = name.partition("/")
            path = f"providers/{provider}/models/{model}.toml"
            if not MODEL_PATH.fullmatch(path) or ".." in Path(path).parts:
                raise ValueError(f"invalid --model provider/model: {name}")
            paths.append(path)

    active = {}
    last_commit = {}
    intervals = []
    for sha, at, path, (provider, model), deleted in commits(repo, paths):
        if at >= until:
            continue
        if at <= 0 or at < last_commit.get(path, 0):
            raise ValueError(f"{sha}:{path}: nonchronological commit timestamp")
        last_commit[path] = at
        date = (EPOCH + timedelta(milliseconds=at)).strftime("%Y-%m-%dT%H:%M:%SZ")
        citation = f"{UPSTREAM}/{sha}/{path}@{date}"
        try:
            rates = {} if deleted else model_rates(
                tomllib.loads(git(repo, "show", f"{sha}:{path}").decode("utf-8")), provider,
            )
        except ValueError as error:
            raise ValueError(f"{sha}:{path}: {error}") from error

        previous = active.setdefault(path, {})
        for selector, old in list(previous.items()):
            if rates.get(selector) != (old["amount"], old["source"]):
                previous.pop(selector)
                if old["valid_from"] < at:
                    intervals.append(dict(old, valid_to=at))
        for (fast, size, kind), (amount, source) in rates.items():
            previous.setdefault((fast, size, kind), {
                "provider": provider, "model": model,
                "selector": {"fast": fast, "threshold": size, "kind": kind},
                "valid_from": at, "valid_to": until, "amount": amount,
                "source": source, "effective_date_source": citation,
            })
    intervals.extend(interval for rates in active.values() for interval in rates.values())
    return sorted(intervals, key=lambda r: (
        r["provider"], r["model"], r["selector"]["fast"], r["selector"]["threshold"] or 0,
        r["selector"]["kind"], r["valid_from"],
    ))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--models-dev-repo", type=Path, required=True)
    parser.add_argument("--until", required=True, help="exclusive RFC 3339 cutoff (UTC)")
    parser.add_argument("--model", action="append", default=[], help="provider/model (repeatable)")
    args = parser.parse_args()
    try:
        end = datetime.fromisoformat(args.until)
        if end.utcoffset() != timedelta(0) or end <= EPOCH or end.microsecond % 1000:
            raise ValueError("--until must be UTC after the epoch, with at most millisecond precision")
        end_ms = (end - EPOCH) // timedelta(milliseconds=1)
        intervals = seed(args.models_dev_repo, end_ms, args.model)
    except (ValueError, OverflowError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
    print(json.dumps(intervals, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
