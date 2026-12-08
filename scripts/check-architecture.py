#!/usr/bin/env python3
"""Check source layers and Cargo production dependencies without building.

The source scan checks canonical imports. Cargo metadata checks internal package
ownership and the resolved production graph for each distribution profile.
"""
import json
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
LAYERS = {"core", "local", "api", "host", "adapters", "composition", "products"}
ALLOWED = {
    "core": {"core"},
    "local": {"local"},
    "api": {"core", "local", "api"},
    "composition": {"core", "composition"},
    "host": {"core", "local", "api", "host", "composition"},
    "adapters": {"core", "local", "api", "host", "adapters"},
    "products": {"core", "local", "api", "composition", "products"},
}
FOUNDATION = {"storage", "identity.rs", "instance_lock.rs", "nat", "net",
              "transport", "protocol", "discovery", "relay"}
WORKSPACE_DEPENDENCIES = {
    "veytrane-desktop-ui": set(),
    "veytrane-transport": set(),
    "veytrane-node": {"veytrane-transport"},
    "veytrane-files": {
        "veytrane-desktop-ui", "veytrane-management", "veytrane-node", "veytrane-transport"
    },
    "veytrane-speed": {"veytrane-node", "veytrane-transport"},
    "veytrane-tcp": {"veytrane-node", "veytrane-transport"},
    "veytrane-management": {"veytrane-transport"},
    "veytrane-http-auth": {"veytrane-transport"},
    "veytrane-web-management": {
        "veytrane-files", "veytrane-http-auth", "veytrane-management", "veytrane-transport"
    },
}
PROFILE_EXCLUSIONS = {
    "": {"veytrane-files", "gpui", "rusqlite"},
    "node-runtime": {
        "veytrane-management", "veytrane-files", "veytrane-web-management",
        "veytrane-speed", "axum", "dirs", "gpui", "rusqlite",
    },
    "agent-base": {"veytrane-files", "veytrane-web-management", "axum", "gpui", "rusqlite"},
    "agent-standard": {"veytrane-files", "gpui", "rusqlite"},
    "agent-full": {"gpui", "rusqlite"},
    "desktop-client": {
        "veytrane-files", "veytrane-speed", "veytrane-tcp", "veytrane-web-management",
        "axum", "cap-std", "rusqlite",
    },
    "desktop-files": {
        "veytrane-speed", "veytrane-tcp", "veytrane-web-management",
        "axum", "cap-std", "rusqlite",
    },
    "live": {
        "veytrane-management", "veytrane-files", "veytrane-web-management",
        "veytrane-speed", "gpui", "rusqlite"
    },
    "sub2api-client,sub2api-gateway": {
        "veytrane-management", "veytrane-files", "veytrane-web-management",
        "veytrane-speed", "axum", "gpui", "rusqlite"
    },
    "standalone": {
        "veytrane-files", "veytrane-node", "veytrane-management", "veytrane-web-management", "gpui"
    },
    "standalone-files": {"veytrane-node", "veytrane-management", "veytrane-web-management", "gpui"},
}


def violations(root):
    errors = []
    paths = (path for directory in ("src", "apps", "crates", "extensions")
             for path in (root / directory).rglob("*.rs"))
    for path in sorted(paths):
        relative = path.relative_to(root)
        parts = relative.parts
        # Keep line numbers stable, ignore line comments/doc comments.
        lines = [line.split("//", 1)[0] for line in path.read_text(encoding="utf-8").splitlines()]
        code = "\n".join(lines)

        def reject(pattern, reason):
            for match in re.finditer(pattern, code):
                line = code.count("\n", 0, match.start()) + 1
                errors.append(f"{relative}:{line}: {reason}")

        layer = None
        if parts[:2] == ("src", "node") and len(parts) > 3:
            layer = parts[2]
        elif parts[:4] == ("apps", "agent", "src", "host"):
            layer = "host"
        if layer is not None:
            if layer not in LAYERS:
                errors.append(f"{relative}: unknown node layer {layer}")
                continue
            reject(r"\bdesktop\s*::", "node must not depend on desktop presentation")
            allowed = ALLOWED[layer]
            if (parts == ("src", "node", "core", "session", "test_support.rs")
                    and code.lstrip().startswith("#![cfg(test)]\n")):
                allowed = allowed | {"composition"}
            for match in re.finditer(r"\bcrate::node::(\w+)", code):
                dependency = match[1]
                if dependency not in allowed:
                    line = code.count("\n", 0, match.start()) + 1
                    errors.append(f"{relative}:{line}: {layer} -> {dependency} is forbidden; use the owning layer")
            reject(r"\bcrate::node::\s*\{", "use explicit layer imports")
        if parts[0] == "src" and parts[1] in FOUNDATION:
            reject(r"\b(?:node|desktop)\s*::", "foundation must not depend on node/desktop")
        extension_package = (
            parts[:2] == ("extensions", "p2p-file")
            and len(parts) > 2
            and parts[2] in {"veytrane-desktop-ui", "veytrane-files"}
        )
        if parts[:2] == ("apps", "web-management") or parts[0] == "crates" or extension_package:
            reject(r"\bp2p_file\s*::", "workspace packages must not borrow the root runtime")
        if parts[:5] == ("extensions", "p2p-file", "veytrane-files", "src", "desktop"):
            reject(r"\bAgentShell\b|\bDesktopShell\b", "file views must not depend on the desktop shell")
        if parts[0] == "apps" and parts[1] in {"live", "sub2api"}:
            reject(r"\bcrate::node::(?:adapters|api|host|local)\s*::",
                   "products must assemble their own node outside the Agent host")
            reject(r"\bsuper::(?:live|sub2api)\s*::",
                   "products must share helpers through the common runtime module")
        if parts[:2] == ("extensions", "standalone-cli"):
            reject(r"\bp2p_file::(?:node|desktop)\b|\bp2p_file::\s*\{",
                   "standalone CLI must use the standalone protocols and transport")
        if parts[:2] == ("apps", "node-cli"):
            reject(r"\bcrate::node::(?!host::configuration\b)(?:\w+|\s*\{)|\bcrate::desktop\b",
                   "management CLI must use IPC and the local configuration operations")
        desktop = parts[4:] if parts[:4] == ("extensions", "p2p-file", "desktop", "src") else None
        if desktop:
            desktop_module = desktop[0].removesuffix(".rs")
            reject(r"\b(?:crate|p2p_file)::(?:node\b|\s*\{[^}]*\bnode\b)",
                   "desktop must use management contracts instead of Agent/core/product modules")
            if desktop_module == "agent_shell":
                reject(r"\blegacy\s*::|\bDesktopShell\b",
                       "Agent desktop must not borrow the embedded legacy runtime")
            if desktop_module in {"ui", "platform"}:
                reject(r"\blegacy\s*::|\bDesktopShell\b|\bAgentShell\b|crate::desktop::agent_shell\b",
                       "shared UI/native primitives must not depend on shell owners")
    return errors


def metadata(root, *arguments):
    output = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", *arguments],
        cwd=root,
        encoding="utf-8",
    )
    return json.loads(output)


def cargo_violations(root):
    errors = []
    declared = metadata(root, "--no-deps")
    internal = {package["name"] for package in declared["packages"]}
    for package in declared["packages"]:
        name = package["name"]
        if name == "p2p_file":
            continue
        if name not in WORKSPACE_DEPENDENCIES:
            errors.append(f"{name}: missing workspace dependency policy")
            continue
        actual = {
            dependency["name"] for dependency in package["dependencies"]
            if dependency["kind"] is None and dependency["name"] in internal
        }
        for dependency in sorted(actual - WORKSPACE_DEPENDENCIES[name]):
            errors.append(f"{name} -> {dependency}: forbidden production dependency")

    for features, excluded in PROFILE_EXCLUSIONS.items():
        command = [
            "cargo", "tree", "--locked", "-p", "p2p_file",
            "-e", "normal",
            "--prefix", "none", "--format", "{p}",
        ]
        if features:
            command.extend(["--no-default-features", "--features", features])
        output = subprocess.check_output(command, cwd=root, encoding="utf-8")
        dependencies = {line.split()[0] for line in output.splitlines() if line.strip()}
        for dependency in sorted(dependencies & excluded):
            errors.append(f"{features or 'default'} links forbidden production dependency {dependency}")
    return errors


if __name__ == "__main__":
    errors = violations(ROOT) + cargo_violations(ROOT)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        sys.exit(1)
    print("Architecture boundaries OK: source layers and Cargo production profiles.")
