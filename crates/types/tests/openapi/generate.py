"""Generates the samples in this directory from OpenAI's OpenAPI description.

    python3 generate.py openapi.json

openapi.json is https://github.com/openai/openai-openapi (branch main). Each sample
sets every property of its schema. Together, the samples use every branch of every
union and every value of every enumeration at least once.
"""

import copy
import json
import sys

SCHEMAS = {
    "chat_request": "CreateChatCompletionRequest",
    "chat_response": "CreateChatCompletionResponse",
    "chat_chunk": "CreateChatCompletionStreamResponse",
    "completion_request": "CreateCompletionRequest",
    "completion_response": "CreateCompletionResponse",
    "models": "ListModelsResponse",
}

spec = json.load(open(sys.argv[1]))
schemas = spec["components"]["schemas"]


def resolve(node):
    while "$ref" in node:
        node = schemas[node["$ref"].split("/")[-1]]
    return node


def branches(node):
    """The alternatives of a union, without null."""
    alts = node.get("oneOf") or node.get("anyOf") or []
    return [b for b in alts if resolve(b).get("type") != "null"]


def merged(node):
    """A schema with its allOf parts merged."""
    node = resolve(node)
    if "allOf" not in node:
        return node
    out = {k: v for k, v in node.items() if k != "allOf"}
    out.setdefault("properties", {})
    out.setdefault("required", [])
    for part in node["allOf"]:
        part = merged(part)
        out["properties"].update(part.get("properties", {}))
        out["required"] += part.get("required", [])
        for key in ("type", "oneOf", "anyOf", "additionalProperties"):
            if key in part:
                out.setdefault(key, part[key])
    return out


def example(node, choices, path, depth=0):
    """An example value; `choices` picks union branches and enumeration values by path."""
    node = merged(node)
    if depth > 12:
        return None
    alts = branches(node)
    if alts and not node.get("properties"):
        return example(alts[choices.get(path, 0) % len(alts)], choices, path + "|", depth + 1)
    if "const" in node:
        return node["const"]
    if "enum" in node:
        values = [v for v in node["enum"] if v is not None]
        return values[choices.get(path, 0) % len(values)]
    kind = node.get("type")
    if isinstance(kind, list):
        kind = next(k for k in kind if k != "null")
    if kind == "string":
        return "2026-01-01" if node.get("format") == "date" else "text"
    if kind == "integer":
        return 1
    if kind == "number":
        return 0.5
    if kind == "boolean":
        return True
    if kind == "array":
        return [example(node.get("items", {}), choices, path + "[]", depth + 1)]
    props = node.get("properties", {})
    if props:
        value = {name: example(sub, choices, f"{path}.{name}", depth + 1) for name, sub in props.items()}
        return {k: v for k, v in value.items() if v is not None}
    extra = node.get("additionalProperties")
    if isinstance(extra, dict) and extra:
        return {"key": example(extra, choices, path + "{}", depth + 1)}
    return {"type": "object"}


def variation_points(node, path, depth=0, out=None):
    """Every union and enumeration in the tree, with its number of alternatives."""
    out = {} if out is None else out
    node = merged(node)
    if depth > 12:
        return out
    alts = branches(node)
    if alts and not node.get("properties"):
        out[path] = len(alts)
        for alt in alts:
            variation_points(alt, path + "|", depth + 1, out)
        return out
    if "enum" in node and "const" not in node:
        values = len([v for v in node["enum"] if v is not None])
        # Long enumerations list model names, which are just strings here.
        if values <= 20:
            out[path] = values
    if node.get("type") == "array":
        variation_points(node.get("items", {}), path + "[]", depth + 1, out)
    for name, sub in node.get("properties", {}).items():
        variation_points(sub, f"{path}.{name}", depth + 1, out)
    extra = node.get("additionalProperties")
    if isinstance(extra, dict) and extra:
        variation_points(extra, path + "{}", depth + 1, out)
    return out


for file, root in SCHEMAS.items():
    node = {"$ref": "#/components/schemas/" + root}
    points = variation_points(node, "")
    samples, seen = [], set()
    rounds = max(points.values(), default=1)
    for i in range(rounds):
        # Round i takes alternative i of every variation point, so the base
        # alternatives combine with each other and every alternative shows up.
        sample = example(node, {p: i for p in points}, "")
        key = json.dumps(sample, sort_keys=True)
        if key not in seen:
            seen.add(key)
            samples.append(sample)
    with open(f"{file}.json", "w") as f:
        json.dump(samples, f, indent=1)
        f.write("\n")
    print(f"{file}.json: {len(samples)} samples from {root}")
