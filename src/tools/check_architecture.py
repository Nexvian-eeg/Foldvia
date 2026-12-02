"""Check production crate dependency boundaries (Python 3.11+, no packages)."""
from pathlib import Path
import re
import tomllib

ROOT = Path(__file__).resolve().parents[1]
# Application composition is allowed in core; lower layers cannot call it.
ALLOWED = {
    "protocol": set(),
    "transport": {"protocol"},
    "media": {"protocol"},
    "platform": {"protocol"},
    "core": {"protocol", "transport", "media", "platform"},
    "server": {"protocol", "transport"},
    "client": {"protocol", "platform", "core"},
    "release-tool": {"core"},
}
# The UI submits intents to core and must not grow a second network client.
UI_NETWORK = re.compile(
    r"\b(?:std::net|tokio::net|quinn|reqwest|axum|rustls|socket2|UdpSocket|TcpListener|TcpStream)\b"
)
UNSAFE_CODE = re.compile(r"\bunsafe\s*(?:\{|fn\b|impl\b|extern\b)")

def check():
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())
    members = {Path(m).name for m in workspace["workspace"]["members"]}
    assert members == ALLOWED.keys(), "Declare ownership for new workspace crates"
    for name, allowed in ALLOWED.items():
        manifest = tomllib.loads((ROOT / "crates" / name / "Cargo.toml").read_text())
        tables = [manifest]
        tables.extend(manifest.get("target", {}).values())
        for table in tables:
            # Dev dependencies may compose the entire system in integration tests.
            for kind in ("dependencies", "build-dependencies"):
                for alias, spec in table.get(kind, {}).items():
                    package = spec.get("package", alias) if isinstance(spec, dict) else alias
                    if package.startswith("foldvia-"):
                        target = package.removeprefix("foldvia-")
                        assert target in allowed, f"{name} -> {target}: dependency violates ownership"
                    if name == "client":
                        assert package not in {"reqwest", "quinn", "axum", "rustls", "socket2"}, f"UI must submit intents to core, not use {package}"
    for name in ALLOWED:
        for path in (ROOT / "crates" / name / "src").rglob("*.rs"):
            source = path.read_text(encoding="utf-8")
            if name != "platform":
                assert not UNSAFE_CODE.search(source), f"{path}: only platform may contain unsafe code"
            if name == "client":
                assert not UI_NETWORK.search(source), f"{path}: UI must not own sockets, HTTP or TLS"
    print("Production dependency, unsafe and UI network boundaries passed for all eight crates")

if __name__ == "__main__":
    check()
