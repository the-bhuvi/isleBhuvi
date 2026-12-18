#!/usr/bin/env python3
"""Give classes in the staged Bhuvi extension unique process-wide GType names."""

import re
import sys
from pathlib import Path


ROOT = Path(sys.argv[1])
CLASS_CALL = re.compile(r"GObject\.registerClass\s*\(")
CLASS_DECLARATION = re.compile(r"\bclass\s+([A-Za-z_$][\w$]*)\s+extends\b")
SHADER_EFFECT = re.compile(r"\bshaderEffect\(\s*['\"]([A-Za-z_$][\w$]*)['\"]")


def type_prefix(path: Path) -> str:
    parts = ["IsleBhuvi"]
    parts.extend(part[:1].upper() + part[1:] for part in path.relative_to(ROOT / "src").with_suffix("").parts)
    return "".join(parts)


def transform(path: Path, names: set[str]) -> None:
    if path.name == "gtype.js":
        return
    source = path.read_text()
    if path.name == "shader.js":
        source, count = re.subn(
            r"const GTypeName = `IsleShader\$\{name\}`;",
            "const GTypeName = `IsleBhuviShader${name}`;",
            source,
        )
        if count != 1:
            raise SystemExit(f"{path}: expected one dynamic shader GType name, found {count}")
        path.write_text(source)
        return

    calls = list(CLASS_CALL.finditer(source))
    if not calls:
        return

    changes = []
    prefix = type_prefix(path)
    for call in calls:
        declaration = CLASS_DECLARATION.search(source, call.end())
        if declaration is None:
            raise SystemExit(f"{path}:{source.count(chr(10), 0, call.start()) + 1}: no named class for GType")
        name = f"{prefix}{declaration.group(1)}"
        if not name.isascii() or not name.isalnum() or not name[0].isalpha():
            raise SystemExit(f"{path}: invalid GType name {name!r}")
        if name in names:
            raise SystemExit(f"duplicate Bhuvi GType name: {name}")
        names.add(name)
        changes.append((call.start(), call.end(), f"registerBhuviClass('{name}', "))

    for start, end, replacement in reversed(changes):
        source = source[:start] + replacement + source[end:]

    relative = "./gtype.js" if path.parent == ROOT / "src" else "../gtype.js"
    import_line = f"import {{registerBhuviClass}} from '{relative}';\n"
    gobject_import = re.search(r"^import GObject from 'gi://GObject';\n", source, re.MULTILINE)
    if gobject_import is None:
        raise SystemExit(f"{path}: GObject class registrations without a GObject import")
    source = source[:gobject_import.end()] + import_line + source[gobject_import.end():]
    path.write_text(source)


names: set[str] = set()
for javascript in sorted((ROOT / "src").rglob("*.js")):
    transform(javascript, names)

# Shader effects have their own dynamic names and bypass the static class helper.
shader = (ROOT / "src/shader.js").read_text()
if "IsleBhuviShader${name}" not in shader:
    raise SystemExit("shader.js does not use the Bhuvi GType namespace")

shader_effect_names = [
    match.group(1)
    for javascript in (ROOT / "src").rglob("*.js")
    for match in SHADER_EFFECT.finditer(javascript.read_text())
]
shader_names = {f"IsleBhuviShader{name}" for name in shader_effect_names}
if len(shader_names) != len(shader_effect_names):
    raise SystemExit("duplicate Bhuvi shader GType name")
if names.intersection(shader_names):
    raise SystemExit("a shader GType name conflicts with a registered class")
if any(not name.isascii() or not name.isalnum() or not name[0].isalpha() for name in shader_names):
    raise SystemExit("a shader effect has an invalid Bhuvi GType name")

print(f"Namespaced {len(names)} static GObject classes and {len(shader_names)} dynamic shader effects.")
