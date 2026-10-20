"""Writes the app's licence notices from what scripts/update-licenses.sh
collected (run that, not this).

Output, in --out (replaced as a whole):

  index.json      {"app": component, "sections": [{"title", "components"}],
                   "texts": {key: title}}; a component is {"name",
                   "version", "license", "url", "source", "note", "texts":
                   [key]} (and "artifact": Maven coordinates), without the
                   empty fields.
  texts/KEY.txt   The licence texts and notices, each once.

The licence of each component is the one it's used under (the first of
scripts/licenses/about.toml's list it offers), with the texts that come with
it (its own copy, with its copyright lines, where it has one), and any
NOTICE or third-party notice files. Licences this script doesn't know fail
it: review them, then add them here.
"""

import argparse
import hashlib
import json
import re
import shutil
import tomllib
import zipfile
from io import BytesIO
from pathlib import Path

# Maven licences used, in order of preference where a POM offers several
# (Maven's meaning of several licences: a choice).
MAVEN_ACCEPTED = ["MIT", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "MPL-2.0", "LGPL-2.1-or-later"]
SDK_LICENSE = "Android Software Development Kit License"

# Licence files beyond the ones cargo-about picks and the notices found by
# name (extra_files): code these crates took from elsewhere.
CRATE_FILES = {
    # Parts derived from Tailscale.
    "iroh": ["LICENSE-BSD3"],
    "iroh-relay": ["LICENSE-BSD3"],
    # Which code is under which licence; Apache-2.0 for code from BoringSSL.
    "ring": ["LICENSE", "LICENSE-BoringSSL"],
}

# Directories of a crate whose files aren't built into the library.
SKIP_DIRS = {"tests", "test", "benches", "examples", "fuzz", "docs", "doc", ".github", "ci", "target"}

# Components bundled inside a Maven artifact, with their licence text in
# scripts/licenses/ (check it when the artifact's version changes).
BUNDLED = {
    "net.java.dev.jna:jna": [
        {
            "name": "libffi (in JNA's native library)",
            "license": "MIT",
            "url": "https://sourceware.org/libffi/",
            "source": "https://github.com/java-native-access/jna/tree/{version}/native/libffi",
            "file": "libffi.txt",
        }
    ],
}

NAMES = {"org.mozilla.geckoview:geckoview": "GeckoView"}

GECKOVIEW_NOTE = (
    "The browser engine: Firefox's, as a library. It includes many third-party "
    "libraries under their own licences, some of them under the LGPL; their "
    "notices are in the engine itself, under About Kith → Browser engine licences "
    "(about:license). The source code of this version, those libraries included, "
    "is at the source link."
)
GMS_NOTE = (
    "Google's client library for Google Play services, which GeckoView uses for "
    "Web Authentication. Not open source; the open source code it includes is "
    "listed under \"In Google Play services\"."
)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--crates", type=Path, required=True, help="cargo tree output: the crates in the library")
    p.add_argument("--crates-json", type=Path, required=True, help="cargo about's JSON for tunnel-ffi")
    p.add_argument("--std-json", type=Path, required=True, help="cargo about's JSON for std")
    p.add_argument("--std-dir", type=Path, required=True, help="rust-src's library/")
    p.add_argument("--rustc-version", required=True)
    p.add_argument("--maven", type=Path, required=True, help="the licenseReport Gradle task's output")
    p.add_argument("--spdx", type=Path, required=True, help="SPDX licence texts, <id>.txt")
    p.add_argument("--repo", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    args = p.parse_args()

    texts = Texts(args.spdx)
    workspace = tomllib.loads((args.repo / "Cargo.toml").read_text())["workspace"]["package"]
    app = component(
        name="Kith",
        license=workspace["license"],
        url=workspace["repository"],
        source=workspace["repository"],
        texts=[
            texts.add("MIT", (args.repo / "LICENSE-MIT").read_text(), "Kith-MIT"),
            texts.add("Apache-2.0", (args.repo / "LICENSE-APACHE").read_text(), "Kith-Apache-2.0"),
        ],
    )
    android, gms = maven_components(json.loads(args.maven.read_text()), args.repo, texts)
    rust = crate_components(args, texts)
    sections = [
        {"title": "Android libraries", "components": sort(android)},
        {"title": "Rust crates (the tunnel)", "components": sort(rust)},
        {"title": "In Google Play services", "components": sort(gms)},
    ]

    shutil.rmtree(args.out, ignore_errors=True)
    (args.out / "texts").mkdir(parents=True)
    used = {key for c in [app] + [c for s in sections for c in s["components"]] for key in c.get("texts", [])}
    for key in sorted(used):
        (args.out / "texts" / f"{key}.txt").write_text(texts.content[key])
    index = {"app": app, "sections": sections, "texts": {key: texts.titles[key] for key in sorted(used)}}
    (args.out / "index.json").write_text(json.dumps(index, indent=1, ensure_ascii=False) + "\n")

    # The licences components are used under: their SPDX texts.
    counts = {}
    for s in sections:
        for c in s["components"]:
            ids = sorted({texts.titles[k] for k in c.get("texts", []) if (args.spdx / f"{texts.titles[k]}.txt").is_file()})
            used_under = " AND ".join(ids) or c.get("license") or "(its own text)"
            counts[used_under] = counts.get(used_under, 0) + 1
    print(f"{sum(counts.values())} components, {len(used)} texts; used under:")
    for license, n in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])):
        print(f"  {n:4}  {license}")


class Texts:
    """Licence texts by key, each content once. A text that is an SPDX
    licence's standard text gets that licence's id as its key."""

    def __init__(self, spdx):
        self.spdx = spdx
        self.content, self.titles, self.keys = {}, {}, {}

    def standard(self, spdx_id):
        path = self.spdx / f"{spdx_id}.txt"
        if not path.is_file():
            raise SystemExit(f"no SPDX text for {spdx_id} in {self.spdx}")
        return normalize(path.read_text())

    def add(self, title, text, hint):
        text = normalize(text)
        if (self.spdx / f"{title}.txt").is_file() and squash(text) == squash(self.standard(title)):
            text, hint = self.standard(title), title
        digest = hashlib.sha256(text.encode()).hexdigest()
        if digest in self.keys:
            return self.keys[digest]
        key = base = re.sub(r"[^A-Za-z0-9._+-]+", "-", re.sub(r"\.(txt|md)$", "", hint)).strip("-")
        n = 2
        while key in self.content:
            key, n = f"{base}-{n}", n + 1
        self.content[key], self.titles[key], self.keys[digest] = text, title, key
        return key


def normalize(text):
    # Runs of blank lines collapsed: a crate's copies of one licence that
    # differ only in those (miniz_oxide's LICENSE and LICENSE-MIT.md) give
    # the same text whichever one cargo-about picks (directory order).
    lines = [line.rstrip() for line in text.replace("\r\n", "\n").replace("\r", "\n").split("\n")]
    return re.sub(r"\n{3,}", "\n\n", "\n".join(lines).strip("\n")) + "\n"


def squash(text):
    return " ".join(text.split())


def component(**fields):
    return {k: v for k, v in fields.items() if v}


def sort(components):
    return sorted(components, key=lambda c: (c["name"].lower(), c.get("version", "")))


def crate_components(args, texts):
    """The Rust crates compiled into the library, and the standard library."""
    shipped = set()
    for line in args.crates.read_text().splitlines():
        name, version = line.split()[:2]
        shipped.add((name, version.removeprefix("v")))

    by_crate, crates = {}, {}
    for path, ours in ((args.crates_json, True), (args.std_json, False)):
        about = json.loads(path.read_text())
        for entry in about["crates"]:
            package = entry["package"]
            key = (package["name"], package["version"])
            if ours and key not in shipped:
                continue  # in cargo-about's graph, not in the library (proc macros)
            crates.setdefault(key, (package, entry["license"]))
        for license in about["licenses"]:
            for user in license["used_by"]:
                key = (user["crate"]["name"], user["crate"]["version"])
                by_crate.setdefault(key, []).append((license["id"], license["text"]))
    missing = shipped - crates.keys()
    if missing:
        raise SystemExit(f"cargo-about has nothing on {sorted(missing)}")

    repo = args.repo.resolve()
    library = args.std_dir.resolve()
    result, std = [], {"texts": [], "crates": []}
    for key in sorted(crates):
        package, expression = crates[key]
        name, version = key
        crate_dir = Path(package["manifest_path"]).parent.resolve()
        if crate_dir.is_relative_to(repo):
            continue  # Kith's own crates: the app's licence
        crate_texts = []
        for spdx_id, text in sorted(set(by_crate.get(key, []))):
            crate_texts.append(texts.add(spdx_id, text, f"{spdx_id}-{name}"))
        for rel in extra_files(name, crate_dir):
            crate_texts.append(texts.add(str(rel), (crate_dir / rel).read_text(errors="replace"), f"{name}-{rel}"))
        if not crate_texts:
            raise SystemExit(f"no licence text for {name} {version}")
        if crate_dir.is_relative_to(library) and not crate_dir.is_relative_to(library / "vendor"):
            # In the Rust tree: one entry for the standard library.
            std["crates"].append((name, expression))
            std["texts"] += crate_texts
            continue
        registry = (package.get("source") or "").startswith("registry+")
        result.append(component(
            name=name,
            version=version,
            license=expression,
            url=package.get("repository") or package.get("homepage"),
            source=f"https://crates.io/crates/{name}/{version}" if registry else package.get("repository"),
            texts=list(dict.fromkeys(crate_texts)),
        ))

    # compiler_builtins' licence file is in its repository's root, a level up.
    builtins = library / "compiler-builtins" / "LICENSE.txt"
    std["texts"].append(texts.add("compiler-builtins/LICENSE.txt", builtins.read_text(), "compiler-builtins"))
    others = [f"{name} ({expression})" for name, expression in sorted(std["crates"]) if expression != "MIT OR Apache-2.0"]
    result.append(component(
        name="Rust standard library",
        version=args.rustc_version,
        license="MIT OR Apache-2.0",
        url="https://www.rust-lang.org",
        source=f"https://github.com/rust-lang/rust/tree/{args.rustc_version}/library",
        note="The crates " + ", ".join(sorted(name for name, _ in std["crates"])) + " of the Rust project"
        + (f"; {', '.join(others)}" if others else "") + ".",
        texts=list(dict.fromkeys(std["texts"])),
    ))

    # The Kotlin bindings to the library are generated from uniffi's templates.
    lock = tomllib.loads((args.repo / "Cargo.lock").read_text())
    bindgen = next(p for p in lock["package"] if p["name"] == "uniffi_bindgen")
    result.append(component(
        name="uniffi_bindgen (generated Kotlin bindings)",
        version=bindgen["version"],
        license="MPL-2.0",
        url="https://github.com/mozilla/uniffi-rs",
        source=f"https://crates.io/crates/uniffi_bindgen/{bindgen['version']}",
        note="The app's Kotlin bindings to the tunnel library are generated from uniffi_bindgen's templates.",
        texts=[texts.add("MPL-2.0", texts.standard("MPL-2.0"), "MPL-2.0")],
    ))
    return result


def extra_files(name, crate_dir):
    """Notices in a crate besides its own licence: NOTICE, COPYRIGHT and
    third-party files at the top, licence files further down (code taken
    from elsewhere), and CRATE_FILES."""
    found = set()
    for path in crate_dir.rglob("*"):
        rel = path.relative_to(crate_dir)
        if not path.is_file() or any(part in SKIP_DIRS for part in rel.parts[:-1]):
            continue
        if path.suffix in {".rs", ".toml", ".json", ".c", ".h", ".S", ".py", ".sh", ".yml"}:
            continue
        if len(rel.parts) == 1:
            if re.match(r"(?i)(notice|copyright)|.*third[-_]?party", rel.name):
                found.add(rel)
        elif re.match(r"(?i)(licen[cs]e|copying|notice)", rel.name):
            found.add(rel)
    for rel in CRATE_FILES.get(name, []):
        if not (crate_dir / rel).is_file():
            raise SystemExit(f"{name}: no {rel} (CRATE_FILES in {__file__})")
        found.add(Path(rel))
    return sorted(found)


def pom_license(license):
    name, url = license.get("name") or "", license.get("url") or ""
    both = f"{name} {url}"
    if re.search(r"apache", both, re.I) and re.search(r"2\.0", both):
        return "Apache-2.0"
    if re.search(r"mozilla public license.*2\.0|mozilla\.org/MPL/2\.0", both, re.I):
        return "MPL-2.0"
    if re.fullmatch(r"(The )?MIT( License)?", name, re.I) or re.search(r"opensource\.org/licenses/MIT\b", url):
        return "MIT"
    if name in MAVEN_ACCEPTED or name == SDK_LICENSE:
        return name
    raise SystemExit(f"unknown licence in a POM: {license} (add it to pom_license in {__file__})")


def maven_components(entries, repo, texts):
    """The release build's Maven dependencies, and what the Google Play
    services ones list as their open source parts."""
    android, gms_parts, files = [], {}, {}
    for entry in entries:
        # An artifact can be on the classpath more than once (variants).
        files.setdefault(f"{entry['group']}:{entry['module']}", []).append(entry["file"])
    for entry in {f"{e['group']}:{e['module']}": e for e in entries}.values():
        coordinates = f"{entry['group']}:{entry['module']}"
        offered = [pom_license(license) for license in entry["licenses"]]
        if not offered:
            raise SystemExit(f"{coordinates}: no licence in its POM or its parents")
        chosen = next((l for l in [*MAVEN_ACCEPTED, SDK_LICENSE] if l in offered), None)
        artifacts = [zipfile.ZipFile(file) for file in sorted(set(files[coordinates]))]
        component_texts = []
        if chosen != SDK_LICENSE:
            component_texts.append(texts.add(chosen, texts.standard(chosen), chosen))
        for artifact in artifacts:
            if chosen == SDK_LICENSE:
                gms_third_party(coordinates, entry["version"], artifact, gms_parts)
            for name, text in notices(artifact):
                component_texts.append(texts.add(name, text, f"{entry['module']}-{name}"))
        android.append(component(
            name=NAMES.get(coordinates) or entry["name"] or entry["module"],
            version=entry["version"],
            license=" OR ".join(offered) if len(offered) > 1 else chosen,
            url=entry["url"] or (entry["licenses"][0].get("url") if chosen == SDK_LICENSE else None),
            source=entry["scm"] or entry["url"] if chosen != SDK_LICENSE else None,
            artifact=coordinates,
            note=GECKOVIEW_NOTE if coordinates == "org.mozilla.geckoview:geckoview"
            else GMS_NOTE if chosen == SDK_LICENSE else None,
            texts=list(dict.fromkeys(component_texts)),
        ))
        for bundled in BUNDLED.get(coordinates, []):
            android.append(component(
                name=bundled["name"],
                license=bundled["license"],
                url=bundled["url"],
                source=bundled["source"].format(version=entry["version"]),
                note=f"Built into {NAMES.get(coordinates) or entry['name']} {entry['version']}.",
                texts=[texts.add(bundled["license"], (repo / "scripts/licenses" / bundled["file"]).read_text(),
                                 f"{bundled['license']}-{bundled['name'].split()[0]}")],
            ))
    gms = [
        component(
            name=name,
            note="In " + ", ".join(sorted(part["in"])) + ".",
            texts=[texts.add(name, text, f"gms-{name}") for text in sorted(part["texts"])],
        )
        for name, part in gms_parts.items()
    ]
    return android, gms


def notices(artifact):
    """NOTICE files in an artifact (an AAR's or JAR's root or META-INF, or in an AAR's JARs)."""
    for name in sorted(artifact.namelist()):
        if re.search(r"(?i)(^|/)notice[^/]*$", name) and not name.endswith(".class"):
            yield name.rsplit("/", 1)[-1], artifact.read(name).decode(errors="replace")
        elif name.endswith(".jar"):
            yield from notices(zipfile.ZipFile(BytesIO(artifact.read(name))))


def gms_third_party(coordinates, version, artifact, parts):
    """A Google Play services AAR's open source parts: third_party_licenses.json
    has each one's byte range in third_party_licenses.txt."""
    if "third_party_licenses.json" not in artifact.namelist():
        return
    index = json.loads(artifact.read("third_party_licenses.json"))
    data = artifact.read("third_party_licenses.txt")
    for name, at in index.items():
        part = parts.setdefault(name, {"in": set(), "texts": set()})
        part["in"].add(f"{coordinates.split(':')[1]} {version}")
        part["texts"].add(normalize(data[at["start"]:at["start"] + at["length"]].decode(errors="replace")))


if __name__ == "__main__":
    main()
