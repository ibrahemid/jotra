"""Install the previous release's MSI, then the new MSI over it with msiexec, then uninstall it.

The release workflow runs this as an administrator on a disposable Windows
runner:
    MSI_UPGRADE_FROM=<previous .msi> MSI_UPGRADE_TO=<new .msi> \\
    MSI_UPGRADE_VERSION=<new version> [MSI_UPGRADE_INSTALL_DIR=<folder>] \\
        python .github/scripts/test_msi_upgrade_legacy.py

MSI_UPGRADE_INSTALL_DIR installs the previous release into that folder instead
of its default one. MSI_UPGRADE_LOG_DIR keeps the msiexec logs there. Without
the first three variables the upgrade and uninstall tests are skipped. Run as a
script, a skipped test fails the run.
"""

from __future__ import annotations

import contextlib
import dataclasses
import datetime
import functools
import io
import json
import ntpath
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from collections.abc import Callable
from unittest import mock

from check_process import ImmediateTextResult, ProcessDeadlineError, prepare_output_streams, run_bounded, start_process

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
PRODUCT = "Jotra"
LEGACY_PRODUCT = "Writ"
MANUFACTURER = "Ibrahem ID"
UPGRADE_CODE = "{AB97CC4D-EEA3-53EE-90D8-3C2767967676}"
INSTALL_DIR_KEY = rf"Software\{MANUFACTURER}\{PRODUCT}"
LEGACY_INSTALL_DIR_KEY = rf"Software\{MANUFACTURER}\{LEGACY_PRODUCT}"
UNINSTALL_KEY = r"Software\Microsoft\Windows\CurrentVersion\Uninstall"
RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
STARTUP_APPROVED_KEY = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
MACHINE_ENVIRONMENT_KEY = r"System\CurrentControlSet\Control\Session Manager\Environment"
USER_ENVIRONMENT_KEY = "Environment"
CLASSES_KEY = r"Software\Classes"
COMMAND_KEY = r"Software\Jotra\Command"
PROTOCOLS = ("jotra", "writ")
COMMANDS = ("jotra", "writ")
LAUNCHER = "jotra-tauri.exe"
LEGACY_LAUNCHER = "writ-tauri.exe"
SHORTCUT = f"{PRODUCT}.lnk"
LEGACY_SHORTCUT = f"{LEGACY_PRODUCT}.lnk"
OPENED_PROGIDS = (f"{PRODUCT}.txt", f"{LEGACY_PRODUCT}.txt")
WINGET_PACKAGE = "ibrahemid.Writ"
SEEDED_APPROVAL = bytes([0x03, 0, 0, 0]) + (133_000_000_000_000_000).to_bytes(8, "little")
FROM_VARIABLE = "MSI_UPGRADE_FROM"
TO_VARIABLE = "MSI_UPGRADE_TO"
VERSION_VARIABLE = "MSI_UPGRADE_VERSION"
INSTALL_DIR_VARIABLE = "MSI_UPGRADE_INSTALL_DIR"
LOG_DIR_VARIABLE = "MSI_UPGRADE_LOG_DIR"
PROGIDS_VARIABLE = "MSI_UPGRADE_PROGIDS"
DATA_DIR_VARIABLE = "JOTRA_DATA_DIR"
DEFAULT_PROGIDS = REPO_ROOT / "src-tauri/wix/legacy-progids.wxs"
MSIEXEC_SUCCESS = {0, 3010}
ERROR_NO_MORE_ITEMS = 259
# MsiInstaller events: a feature check found a broken component (1001, 1004), and
# Windows Installer reconfigured the product (1035).
REPAIR_EVENTS = {1001, 1004, 1035}
SEE_MASK_CLASSNAME = 0x1
SEE_MASK_NOASYNC = 0x100
SEE_MASK_FLAG_NO_UI = 0x400
SW_SHOWNORMAL = 1
OPEN_BY_PROGID = "import sys, test_msi_upgrade_legacy as checks; checks.open_by_progid(*sys.argv[1:])"
LAUNCH_TIMEOUT = 90.0
COMMAND_TIMEOUT = 120.0
MSIEXEC_TIMEOUT = 300.0
LEGACY_LAUNCHER_TIMEOUT = 60.0
WINGET_TIMEOUT = 300.0
STOP_TIMEOUT = 30.0
OPEN_COMMAND = re.compile(r'"([^"]+)" "%1"')
SEMVER_IDENTIFIER = r"(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
SEMVER = re.compile(
    r"(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)"
    rf"(?:-(?P<pre>{SEMVER_IDENTIFIER}(?:\.{SEMVER_IDENTIFIER})*))?"
    r"(?:\+(?P<build>[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?",
    re.ASCII,
)
MSI_FOURTH_FIELD_MAX = 65535


class MsiCheckError(RuntimeError):
    pass


@dataclasses.dataclass(frozen=True)
class UninstallEntry:
    location: str
    key: str
    name: str
    version: str
    publisher: str


@dataclasses.dataclass(frozen=True)
class WingetRow:
    name: str
    package_id: str
    version: str


@dataclasses.dataclass(frozen=True)
class InstallerEvent:
    number: int
    message: str


def get_msi_path(variable: str) -> pathlib.Path | None:
    value = os.environ.get(variable, "")
    if not value:
        return None
    path = pathlib.Path(value).resolve()
    if not path.is_file():
        raise MsiCheckError(f"{variable} names {value}, which is not a file")
    return path


def require_upgrade_inputs() -> tuple[pathlib.Path, pathlib.Path, str]:
    """The previous MSI, the new MSI and its version, or a skip where no upgrade can run."""
    previous = get_msi_path(FROM_VARIABLE)
    current = get_msi_path(TO_VARIABLE)
    version = os.environ.get(VERSION_VARIABLE, "")
    if previous is None or current is None or not version:
        raise unittest.SkipTest(f"{FROM_VARIABLE}, {TO_VARIABLE} and {VERSION_VARIABLE} are not all set")
    if sys.platform != "win32":
        raise unittest.SkipTest("the MSI upgrade runs on Windows only")
    return previous, current, version


@functools.cache
def get_log_dir() -> pathlib.Path:
    folder = pathlib.Path(os.environ.get(LOG_DIR_VARIABLE) or tempfile.mkdtemp(prefix="msi-upgrade-"))
    folder.mkdir(parents=True, exist_ok=True)
    return folder


def run_command(*args: str, env: dict[str, str] | None = None, timeout: float = COMMAND_TIMEOUT) -> subprocess.CompletedProcess[str]:
    return run_bounded(args, timeout=timeout, env=env)


def require_output(result: subprocess.CompletedProcess[str]) -> str:
    if result.returncode != 0:
        command = " ".join(str(arg) for arg in result.args)
        raise MsiCheckError(f"{command} exited {result.returncode}: {result.stderr.strip()}")
    return result.stdout


def get_msi_product_version(version: str) -> str:
    match = SEMVER.fullmatch(version)
    if match is None:
        raise MsiCheckError(f"{version!r} is not a semantic version")
    core = f"{match['major']}.{match['minor']}.{match['patch']}"
    for label, field in (("build metadata", match["build"]), ("pre-release identifier", match["pre"])):
        if field is None:
            continue
        if not field.isdigit() or int(field) > MSI_FOURTH_FIELD_MAX:
            raise MsiCheckError(f"the {label} of {version} must be a number no greater than {MSI_FOURTH_FIELD_MAX} for an MSI")
        return f"{core}.{field}"
    return version


def normalize_dir(path: str) -> str:
    return ntpath.normcase(ntpath.normpath(path.strip().strip('"')))


def parse_progid_extensions(text: str) -> list[str]:
    return re.findall(r'Key="Software\\Classes\\Writ\.([^"\\]+)"', text)


def read_progid_extensions() -> list[str]:
    fragment = pathlib.Path(os.environ.get(PROGIDS_VARIABLE) or DEFAULT_PROGIDS)
    extensions = parse_progid_extensions(fragment.read_text())
    if not extensions:
        raise MsiCheckError(f"{fragment} lists no {LEGACY_PRODUCT}.<ext> ProgIds")
    return extensions


def open_command(install_dir: str) -> str:
    return f'"{pathlib.PureWindowsPath(install_dir, LAUNCHER)}" "%1"'


def get_long_path(path: str) -> str:
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    function = kernel32.GetLongPathNameW
    function.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
    function.restype = wintypes.DWORD
    size = function(path, None, 0)
    buffer = ctypes.create_unicode_buffer(max(size, 1))
    if size == 0 or function(path, buffer, size) == 0:
        raise MsiCheckError(f"GetLongPathNameW({path}) failed with Windows error {ctypes.get_last_error()}")
    return buffer.value


def get_open_command_target(command: object, resolve: Callable[[str], str] = get_long_path) -> str:
    match = OPEN_COMMAND.fullmatch(command) if isinstance(command, str) else None
    if match is None:
        raise MsiCheckError(f'open command {command!r} is not "<program>" "%1"')
    return resolve(match.group(1))


def expand_path_entries(machine: str, user: str, expand=os.path.expandvars) -> list[str]:
    return [expand(entry) for entry in f"{machine};{user}".split(";") if entry.strip()]


def clean_console_line(line: str) -> str:
    line = line.rsplit("\r", 1)[-1]
    while "\b" in line:
        line = re.sub(r"[^\b]?\b", "", line, count=1)
    return line.rstrip()


def parse_winget_table(text: str) -> list[WingetRow]:
    lines = [clean_console_line(line) for line in text.splitlines()]
    header_index = next((i for i, line in enumerate(lines) if re.search(r"\bName\s+Id\s+Version\b", line)), None)
    if header_index is None:
        return []
    header = lines[header_index]
    starts = [header.index(column) for column in ("Name", "Id", "Version")]
    following = re.search(r"\S", header[starts[2] + len("Version") :])
    ends = [starts[1], starts[2], starts[2] + len("Version") + following.start() if following else None]
    rows = []
    for line in lines[header_index + 1 :]:
        if not line.strip() or set(line.strip()) == {"-"}:
            continue
        if re.match(r"^\d+ (upgrades|packages?) ", line.strip()):
            continue
        cells = [line[start:end].strip() for start, end in zip(starts, ends)]
        rows.append(WingetRow(*cells))
    return rows


def get_winget_problem(rows: list[WingetRow]) -> str | None:
    """Why the rows do not show one Jotra under the package id, or None when they do."""
    products = [row for row in rows if row.name in (PRODUCT, LEGACY_PRODUCT)]
    if [(row.name, row.package_id) for row in products] == [(PRODUCT, WINGET_PACKAGE)]:
        return None
    listed = ", ".join(f"{row.name} {row.version} as {row.package_id}" for row in products) or "no entry"
    return f"winget lists {listed}; expected one {PRODUCT} as {WINGET_PACKAGE}"


def parse_repair_events(text: str) -> list[InstallerEvent]:
    """The broken checks and repairs among events given as one JSON object of Id and Message per line."""
    rows = [json.loads(line) for line in text.split("\n") if line.strip()]
    return [InstallerEvent(row["Id"], row["Message"] or "") for row in rows if row["Id"] in REPAIR_EVENTS]


def parse_process_list(text: str) -> list[dict[str, object]]:
    if not text.strip():
        return []
    parsed = json.loads(text)
    return parsed if isinstance(parsed, list) else [parsed]


def read_log_tail(path: pathlib.Path, lines: int = 60) -> str:
    if not path.is_file():
        return f"(no log at {path})"
    raw = path.read_bytes()
    text = raw.decode("utf-16") if raw[:2] == b"\xff\xfe" else raw.decode("utf-8", errors="replace")
    return "\n".join(text.splitlines()[-lines:])


def registry_root(name: str) -> int:
    import winreg

    return {"HKLM": winreg.HKEY_LOCAL_MACHINE, "HKCU": winreg.HKEY_CURRENT_USER}[name]


def read_registry_value(root: str, key: str, name: str, view: int | None = None) -> object | None:
    import winreg

    access = winreg.KEY_READ | (winreg.KEY_WOW64_64KEY if view is None else view)
    try:
        with winreg.OpenKey(registry_root(root), key, 0, access) as handle:
            value, _ = winreg.QueryValueEx(handle, name)
            return value
    except FileNotFoundError:
        return None


def read_install_dir() -> str | None:
    """The install folder the MSI recorded: for every account, or for one account as MSIs before Tauri 2.13 do."""
    for root in ("HKLM", "HKCU"):
        recorded = read_registry_value(root, INSTALL_DIR_KEY, "InstallDir")
        if isinstance(recorded, str) and recorded:
            return recorded
    return None


def registry_key_exists(root: str, key: str) -> bool:
    import winreg

    try:
        winreg.OpenKey(registry_root(root), key, 0, winreg.KEY_READ | winreg.KEY_WOW64_64KEY).Close()
    except FileNotFoundError:
        return False
    return True


def read_path_entries() -> list[str]:
    machine = read_registry_value("HKLM", MACHINE_ENVIRONMENT_KEY, "Path") or ""
    user = read_registry_value("HKCU", USER_ENVIRONMENT_KEY, "Path") or ""
    return expand_path_entries(str(machine), str(user))


def write_registry_value(root: str, key: str, name: str, kind: int, value: object) -> None:
    import winreg

    with winreg.CreateKeyEx(registry_root(root), key, 0, winreg.KEY_SET_VALUE) as handle:
        winreg.SetValueEx(handle, name, 0, kind, value)


def delete_registry_tree(root: str, key: str) -> None:
    import winreg

    access = winreg.KEY_READ | winreg.KEY_WRITE | winreg.KEY_WOW64_64KEY
    try:
        with winreg.OpenKey(registry_root(root), key, 0, access) as handle:
            names = [winreg.EnumKey(handle, index) for index in range(winreg.QueryInfoKey(handle)[0])]
    except FileNotFoundError:
        return
    for name in names:
        delete_registry_tree(root, rf"{key}\{name}")
    winreg.DeleteKeyEx(registry_root(root), key, winreg.KEY_WOW64_64KEY, 0)


def list_uninstall_entries() -> list[UninstallEntry]:
    import winreg

    entries = []
    views = (("HKLM", winreg.KEY_WOW64_64KEY), ("HKLM", winreg.KEY_WOW64_32KEY), ("HKCU", winreg.KEY_WOW64_64KEY))
    for root, view in views:
        try:
            handle = winreg.OpenKey(registry_root(root), UNINSTALL_KEY, 0, winreg.KEY_READ | view)
        except FileNotFoundError:
            continue
        with handle:
            index = 0
            while True:
                try:
                    subkey = winreg.EnumKey(handle, index)
                except OSError:
                    break
                index += 1
                location = rf"{UNINSTALL_KEY}\{subkey}"
                name = read_registry_value(root, location, "DisplayName", view)
                if name in (PRODUCT, LEGACY_PRODUCT):
                    version = read_registry_value(root, location, "DisplayVersion", view) or ""
                    publisher = read_registry_value(root, location, "Publisher", view) or ""
                    view_name = "32-bit" if view == winreg.KEY_WOW64_32KEY else "64-bit"
                    entries.append(UninstallEntry(f"{root} {view_name}", subkey, str(name), str(version), str(publisher)))
    return entries


def get_related_products(upgrade_code: str) -> list[str]:
    import ctypes

    msi = ctypes.windll.msi
    products = []
    index = 0
    while True:
        buffer = ctypes.create_unicode_buffer(39)
        status = msi.MsiEnumRelatedProductsW(upgrade_code, 0, index, buffer)
        if status == ERROR_NO_MORE_ITEMS:
            return products
        if status != 0:
            raise MsiCheckError(f"MsiEnumRelatedProductsW({upgrade_code}, index {index}) returned {status}")
        products.append(buffer.value)
        index += 1


def run_msiexec(action: str, log: pathlib.Path, properties: str = "") -> int:
    command = f'msiexec {action} /qn /norestart /l*v "{log}"{properties}'
    try:
        result = run_bounded(command, timeout=MSIEXEC_TIMEOUT)
    except ProcessDeadlineError as error:
        raise MsiCheckError(f"{error}\nlog tail:\n{read_log_tail(log)}") from error
    if result.returncode not in MSIEXEC_SUCCESS:
        raise MsiCheckError(f"{command} exited {result.returncode}; log tail:\n{read_log_tail(log)}")
    return result.returncode


def install_msi(msi: pathlib.Path, log: pathlib.Path, install_dir: str | None = None) -> None:
    properties = f' INSTALLDIR="{install_dir}"' if install_dir else ""
    returncode = run_msiexec(f'/i "{msi}"', log, properties)
    print(f"installed {msi.name} (msiexec exit {returncode}, log {log})", flush=True)


def uninstall_msi(product_code: str, log: pathlib.Path) -> None:
    returncode = run_msiexec(f"/x {product_code}", log)
    print(f"uninstalled {product_code} (msiexec exit {returncode}, log {log})", flush=True)


def list_processes(image: str) -> list[dict[str, object]]:
    script = (
        f"Get-CimInstance Win32_Process -Filter \"Name='{image}'\" | "
        "Select-Object ProcessId,ExecutablePath,CommandLine | ConvertTo-Json -Compress"
    )
    return parse_process_list(require_output(run_command("powershell", "-NoProfile", "-Command", script)))


def stop_processes(image: str) -> None:
    run_command("taskkill", "/F", "/T", "/IM", image)
    deadline = time.monotonic() + STOP_TIMEOUT
    remaining = list_processes(image)
    while remaining and time.monotonic() < deadline:
        time.sleep(1)
        remaining = list_processes(image)
    if remaining:
        raise MsiCheckError(f"{image} still runs {STOP_TIMEOUT:.0f}s after taskkill: {remaining}")


def open_by_progid(document: str, progid: str) -> None:
    """Opens the document as a file of that type, as Explorer does for a type's default app."""
    import ctypes
    from ctypes import wintypes

    class ShellExecuteInfo(ctypes.Structure):
        _fields_ = [
            ("cbSize", wintypes.DWORD),
            ("fMask", wintypes.ULONG),
            ("hwnd", wintypes.HWND),
            ("lpVerb", wintypes.LPCWSTR),
            ("lpFile", wintypes.LPCWSTR),
            ("lpParameters", wintypes.LPCWSTR),
            ("lpDirectory", wintypes.LPCWSTR),
            ("nShow", ctypes.c_int),
            ("hInstApp", wintypes.HINSTANCE),
            ("lpIDList", wintypes.LPVOID),
            ("lpClass", wintypes.LPCWSTR),
            ("hkeyClass", wintypes.HKEY),
            ("dwHotKey", wintypes.DWORD),
            ("hIcon", wintypes.HANDLE),
            ("hProcess", wintypes.HANDLE),
        ]

    info = ShellExecuteInfo(
        cbSize=ctypes.sizeof(ShellExecuteInfo),
        fMask=SEE_MASK_CLASSNAME | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb="open",
        lpFile=document,
        nShow=SW_SHOWNORMAL,
        lpClass=progid,
    )
    function = ctypes.WinDLL("shell32", use_last_error=True).ShellExecuteExW
    function.argtypes = [ctypes.POINTER(ShellExecuteInfo)]
    function.restype = wintypes.BOOL
    if not function(ctypes.byref(info)):
        raise MsiCheckError(f"ShellExecuteExW({document}) as {progid} failed with Windows error {ctypes.get_last_error()}")


def open_document(document: pathlib.Path, progid: str, data_dir: pathlib.Path) -> None:
    """Runs open_by_progid in a process of its own, since a repair it starts can wait on a dialog."""
    result = run_bounded(
        [sys.executable, "-c", OPEN_BY_PROGID, str(document), progid],
        timeout=LAUNCH_TIMEOUT,
        env={**os.environ, DATA_DIR_VARIABLE: str(data_dir)},
        cwd=pathlib.Path(__file__).resolve().parent,
    )
    require_output(result)


def wait_for_opened(document: pathlib.Path) -> list[dict[str, object]]:
    """The running launchers whose command line names the document, empty when none shows up in time."""
    deadline = time.monotonic() + LAUNCH_TIMEOUT
    while True:
        running = list_processes(LAUNCHER)
        opened = [p for p in running if str(document).lower() in str(p.get("CommandLine") or "").lower()]
        if opened or time.monotonic() >= deadline:
            return opened
        time.sleep(1)


def read_repair_events(since: datetime.datetime) -> list[InstallerEvent]:
    script = (
        "$ErrorActionPreference = 'Stop'; $events = @(); "
        "$since = [datetimeoffset]::Parse($env:EVENTS_SINCE, [cultureinfo]::InvariantCulture).LocalDateTime; "
        "$filter = @{ LogName = 'Application'; ProviderName = 'MsiInstaller'; StartTime = $since }; "
        "try { $events = @(Get-WinEvent -FilterHashtable $filter) } "
        "catch { if ($_.FullyQualifiedErrorId -notlike 'NoMatchingEventsFound,*') { throw } }; "
        "$events | ForEach-Object { $_ | Select-Object Id, Message | ConvertTo-Json -Compress }"
    )
    env = {**os.environ, "EVENTS_SINCE": since.isoformat()}
    return parse_repair_events(require_output(run_command("powershell", "-NoProfile", "-Command", script, env=env)))


def list_winget_rows(winget: str) -> list[WingetRow]:
    result = run_command(
        winget, "list", "--name", PRODUCT, "--accept-source-agreements", "--disable-interactivity", timeout=WINGET_TIMEOUT
    )
    print(f"winget list --name {PRODUCT} (exit {result.returncode}):\n{result.stdout}", flush=True)
    return parse_winget_table(result.stdout)


def read_shortcut_target(path: pathlib.Path) -> str:
    script = "(New-Object -ComObject WScript.Shell).CreateShortcut($env:SHORTCUT_PATH).TargetPath"
    env = {**os.environ, "SHORTCUT_PATH": str(path)}
    return require_output(run_command("powershell", "-NoProfile", "-Command", script, env=env)).strip()


def get_start_menu_dir() -> pathlib.Path:
    return pathlib.Path(os.environ["ProgramData"], "Microsoft/Windows/Start Menu/Programs")


def get_desktop_dirs() -> list[pathlib.Path]:
    return [pathlib.Path(os.environ["PUBLIC"], "Desktop"), pathlib.Path(os.environ["USERPROFILE"], "Desktop")]


def find_desktop_shortcuts(name: str) -> list[pathlib.Path]:
    return [directory / name for directory in get_desktop_dirs() if (directory / name).exists()]


class ParseTests(unittest.TestCase):
    def test_progid_extensions_come_from_the_legacy_keys(self) -> None:
        text = (
            '<RegistryKey Root="HKLM" Key="Software\\Classes\\Writ.txt">\n'
            '<RegistryKey Key="shell\\open">\n'
            '<RegistryKey Root="HKLM" Key="Software\\Classes\\Writ.code-workspace">\n'
            '<RegistryKey Root="HKLM" Key="Software\\Classes\\jotra">\n'
        )
        self.assertEqual(parse_progid_extensions(text), ["txt", "code-workspace"])

    def test_the_repository_fragment_lists_progids(self) -> None:
        extensions = parse_progid_extensions(DEFAULT_PROGIDS.read_text())
        self.assertIn("md", extensions)
        self.assertEqual(len(extensions), len(set(extensions)))

    def test_the_open_command_quotes_the_launcher_and_the_argument(self) -> None:
        self.assertEqual(
            open_command("C:\\Apps\\Writ Custom\\"), '"C:\\Apps\\Writ Custom\\jotra-tauri.exe" "%1"'
        )

    def test_a_protocol_command_names_its_program_through_the_resolved_path(self) -> None:
        long_paths = {"C:\\PROGRA~1\\Writ\\JOTRA-~1.EXE": "C:\\Program Files\\Writ\\jotra-tauri.exe"}
        target = get_open_command_target('"C:\\PROGRA~1\\Writ\\JOTRA-~1.EXE" "%1"', long_paths.__getitem__)
        self.assertEqual(normalize_dir(target), normalize_dir("C:\\Program Files\\Writ\\jotra-tauri.exe"))

    def test_a_protocol_command_without_the_quoted_argument_is_refused(self) -> None:
        for command in ('"C:\\Writ\\jotra-tauri.exe"', 'C:\\Writ\\jotra-tauri.exe "%1"', '"C:\\Writ\\jotra-tauri.exe" %1', None):
            with self.subTest(command=command), self.assertRaises(MsiCheckError):
                get_open_command_target(command, str)

    def test_path_entries_expand_and_skip_blanks(self) -> None:
        entries = expand_path_entries(
            "%SystemRoot%\\system32;;C:\\Program Files\\Writ\\", "C:\\Users\\a\\bin;", lambda text: text.replace("%SystemRoot%", "C:\\Windows")
        )
        self.assertEqual(entries, ["C:\\Windows\\system32", "C:\\Program Files\\Writ\\", "C:\\Users\\a\\bin"])

    def test_a_winget_table_is_read_past_its_spinner(self) -> None:
        arp = "ARP\\Machine\\X64\\{0A1B2C3D-0000-0000-0000-000000000000}"
        text = (
            "   - \r   \\ \r   | \r"
            f"{'Name':<7}{'Id':<57}{'Version':<8}Source\r\n"
            f"{'-' * 78}\r\n"
            f"{'Jotra':<7}{arp:<57}1.0.2\r\n"
            f"{'Writ':<7}{'ibrahemid.Writ':<57}{'1.0.1':<8}winget\r\n"
        )
        self.assertEqual(
            parse_winget_table(text),
            [WingetRow("Jotra", arp, "1.0.2"), WingetRow("Writ", "ibrahemid.Writ", "1.0.1")],
        )

    def test_a_winget_reply_without_a_table_has_no_rows(self) -> None:
        self.assertEqual(parse_winget_table("No installed package found matching input criteria.\n"), [])

    def test_a_process_list_reads_one_object_or_many(self) -> None:
        one = '{"ProcessId":1,"ExecutablePath":"C:\\\\a.exe","CommandLine":"a"}'
        self.assertEqual(len(parse_process_list(one)), 1)
        self.assertEqual(len(parse_process_list(f"[{one},{one}]")), 2)
        self.assertEqual(parse_process_list(""), [])

    def test_a_folder_compares_without_case_quotes_or_trailing_separator(self) -> None:
        self.assertEqual(normalize_dir('"C:\\Program Files\\Writ\\"'), normalize_dir("c:\\program files\\writ"))

    def test_the_product_version_carries_a_candidate_number_as_its_fourth_field(self) -> None:
        cases = {
            "1.1.0": "1.1.0",
            "1.1.0-1": "1.1.0.1",
            "1.0.0-2": "1.0.0.2",
            "1.1.0+7": "1.1.0.7",
            "1.1.0-1+7": "1.1.0.7",
            "1.1.0-65535": "1.1.0.65535",
        }
        for version, expected in cases.items():
            with self.subTest(version=version):
                self.assertEqual(get_msi_product_version(version), expected)

    def test_a_version_the_msi_bundler_refuses_has_no_product_version(self) -> None:
        for version in ("1.1.0-rc.1", "1.1.0-1.2", "1.1.0-65536", "1.1.0+build.1", "1.1.0-01", "1.1", "v1.1.0", "1.1.0-"):
            with self.subTest(version=version), self.assertRaises(MsiCheckError):
                get_msi_product_version(version)

    def test_the_seeded_approval_reads_as_disabled(self) -> None:
        self.assertEqual(len(SEEDED_APPROVAL), 12)
        self.assertEqual(SEEDED_APPROVAL[0], 0x03)

    def test_winget_has_to_list_one_jotra_under_the_package_id(self) -> None:
        arp = "ARP\\Machine\\X64\\{0A1B2C3D-0000-0000-0000-000000000000}"
        listed = WingetRow("Jotra", "ibrahemid.Writ", "1.3.0")
        self.assertIsNone(get_winget_problem([listed]))
        self.assertIsNone(get_winget_problem([WingetRow("Jotra Viewer", "someone.Viewer", "2.0"), listed]))
        cases = {
            arp: [WingetRow("Jotra", arp, "1.3.0")],
            "no entry": [],
            "Writ 1.0.1": [listed, WingetRow("Writ", "ibrahemid.Writ", "1.0.1")],
            "Writ 1.3.0": [WingetRow("Writ", "ibrahemid.Writ", "1.3.0")],
        }
        for named, rows in cases.items():
            with self.subTest(rows=rows):
                self.assertIn(named, get_winget_problem(rows) or "")

    def test_the_event_reader_keeps_a_broken_key_path_and_a_repair(self) -> None:
        broken = (
            "Detection of product '{0F6AE339-C6D9-4251-8F71-B06C158DC816}', feature 'ShortcutsFeature', component "
            "'{506C6D36-A18A-508D-A4D6-C9AFEC62C8B7}' failed.  The resource 'HKEY_CURRENT_USER\\Software\\Ibrahem ID"
            "\\Jotra\\Desktop Shortcut' does not exist."
        )
        events = [(1033, "Windows Installer installed the product."), (1004, broken), (1001, None), (1035, "reconfigured")]
        saved = "".join(json.dumps({"Id": number, "Message": message}) + "\r\n" for number, message in events)
        self.assertEqual(
            parse_repair_events(saved),
            [InstallerEvent(1004, broken), InstallerEvent(1001, ""), InstallerEvent(1035, "reconfigured")],
        )
        self.assertEqual(parse_repair_events(""), [])

    def test_the_install_folder_recorded_for_every_account_comes_first(self) -> None:
        folders = {"HKLM": r"C:\Program Files\Jotra", "HKCU": r"D:\Jotra"}
        for roots, expected in (
            (("HKLM", "HKCU"), folders["HKLM"]),
            (("HKCU",), folders["HKCU"]),
            ((), None),
        ):
            with (
                self.subTest(roots=roots),
                mock.patch.object(sys.modules[__name__], "read_registry_value") as read,
            ):
                read.side_effect = lambda root, key, name: folders[root] if root in roots else None
                self.assertEqual(read_install_dir(), expected)

    def test_a_product_is_removed_by_its_code_and_a_failure_shows_the_log(self) -> None:
        code = "{0F6AE339-C6D9-4251-8F71-B06C158DC816}"
        with tempfile.TemporaryDirectory() as folder:
            log = pathlib.Path(folder, "uninstall.log")
            command = f'msiexec /x {code} /qn /norestart /l*v "{log}"'
            log.write_bytes("Action start 1:02:03: RemoveRegistryValues.\r\n".encode("utf-16"))
            with (
                mock.patch.object(sys.modules[__name__], "run_bounded") as run,
                contextlib.redirect_stdout(io.StringIO()),
            ):
                run.return_value = subprocess.CompletedProcess(command, 3010, "", "")
                uninstall_msi(code, log)
                run.assert_called_once_with(command, timeout=MSIEXEC_TIMEOUT)
                run.return_value = subprocess.CompletedProcess(command, 1603, "", "")
                with self.assertRaisesRegex(MsiCheckError, r"(?s)exited 1603.*RemoveRegistryValues"):
                    uninstall_msi(code, log)
                run.side_effect = ProcessDeadlineError("msiexec was still running after 300s")
                with self.assertRaisesRegex(MsiCheckError, r"(?s)still running after 300s.*RemoveRegistryValues"):
                    uninstall_msi(code, log)

    def test_the_uninstall_comes_after_every_upgrade_check(self) -> None:
        classes = [type(next(iter(tests))) for tests in build_suite()]
        self.assertEqual(classes, [ParseTests, UpgradeTests, UninstallTests])


class UpgradeTests(unittest.TestCase):
    version: str
    product_version: str
    install_dir: str
    legacy_command: str
    legacy_desktop_shortcuts: list[pathlib.Path]

    @classmethod
    def setUpClass(cls) -> None:
        previous, current, version = require_upgrade_inputs()
        import winreg

        cls.version = version
        cls.product_version = get_msi_product_version(version)
        log_dir = get_log_dir()
        requested = os.environ.get(INSTALL_DIR_VARIABLE, "") or None

        install_msi(previous, log_dir / "previous.log", requested)
        old_dir = read_registry_value("HKCU", LEGACY_INSTALL_DIR_KEY, "InstallDir")
        if not isinstance(old_dir, str) or not old_dir:
            raise MsiCheckError(f"{previous.name} left no InstallDir under HKCU\\{LEGACY_INSTALL_DIR_KEY}")
        if requested and normalize_dir(old_dir) != normalize_dir(requested):
            raise MsiCheckError(f"{previous.name} installed into {old_dir}, not the requested {requested}")
        if not pathlib.Path(old_dir, LEGACY_LAUNCHER).is_file():
            raise MsiCheckError(f"{previous.name} left no {LEGACY_LAUNCHER} in {old_dir}")
        cls.install_dir = old_dir
        cls.legacy_desktop_shortcuts = find_desktop_shortcuts(LEGACY_SHORTCUT)
        print(f"previous install: {old_dir}; desktop shortcuts: {cls.legacy_desktop_shortcuts}", flush=True)

        legacy_command = f'"{pathlib.PureWindowsPath(old_dir, LEGACY_LAUNCHER)}" --login'
        write_registry_value("HKCU", RUN_KEY, LEGACY_PRODUCT, winreg.REG_SZ, legacy_command)
        write_registry_value("HKCU", STARTUP_APPROVED_KEY, LEGACY_PRODUCT, winreg.REG_BINARY, SEEDED_APPROVAL)
        cls.legacy_command = legacy_command

        install_msi(current, log_dir / "current.log")

    def tearDown(self) -> None:
        stop_processes(LAUNCHER)

    def test_apps_and_features_lists_one_jotra_entry_under_the_upgrade_code(self) -> None:
        entries = list_uninstall_entries()
        self.assertEqual([entry.name for entry in entries], [PRODUCT], f"Apps and Features entries: {entries}")
        [entry] = entries
        self.assertEqual(entry.version, self.product_version, f"Apps and Features entry: {entry}")
        self.assertEqual(entry.publisher, MANUFACTURER, f"Apps and Features entry: {entry}")
        related = get_related_products(UPGRADE_CODE)
        self.assertEqual(
            [code.upper() for code in related],
            [entry.key.upper()],
            f"products under upgrade code {UPGRADE_CODE}: {related}; Apps and Features key: {entry.key}",
        )

    def test_the_install_folder_is_kept(self) -> None:
        recorded = read_install_dir()
        self.assertIsInstance(recorded, str, f"no InstallDir under {INSTALL_DIR_KEY}")
        self.assertEqual(
            normalize_dir(str(recorded)),
            normalize_dir(self.install_dir),
            f"InstallDir after the upgrade is {recorded}, the previous install used {self.install_dir}",
        )
        for name in (LAUNCHER, LEGACY_LAUNCHER, "jotra.exe", "writ.exe"):
            with self.subTest(file=name):
                self.assertTrue(pathlib.Path(self.install_dir, name).is_file(), f"{name} is missing from {self.install_dir}")
        default = pathlib.Path(os.environ["ProgramW6432"], PRODUCT)
        self.assertFalse(default.exists(), f"the upgrade also created {default}")

    def test_both_commands_resolve_in_a_new_shell(self) -> None:
        entries = read_path_entries()
        self.assertIn(
            normalize_dir(self.install_dir),
            [normalize_dir(entry) for entry in entries],
            f"PATH in the registry after the upgrade: {entries}",
        )
        env = {**os.environ, "PATH": ";".join(entries)}
        for command in COMMANDS:
            with self.subTest(command=command):
                found = run_command("where", command, env=env)
                first = found.stdout.splitlines()[0] if found.stdout.strip() else ""
                self.assertEqual(
                    normalize_dir(first),
                    normalize_dir(str(pathlib.PureWindowsPath(self.install_dir, f"{command}.exe"))),
                    f"where {command} in a new shell: {found.stdout.strip() or found.stderr.strip()}",
                )
                result = run_command("cmd", "/d", "/c", command, "--version", env=env)
                self.assertEqual(result.returncode, 0, f"{command} --version: {result.stdout}{result.stderr}")
                self.assertIn(self.version, result.stdout, f"{command} --version printed {result.stdout.strip()!r}")

    def test_the_path_entry_is_there_once_with_a_machine_wide_key(self) -> None:
        entries = [normalize_dir(entry) for entry in read_path_entries()]
        self.assertEqual(entries.count(normalize_dir(self.install_dir)), 1, f"PATH after the upgrade: {entries}")
        self.assertEqual(read_registry_value("HKLM", COMMAND_KEY, "OnPath"), 1)

    def test_opening_a_file_by_type_starts_no_repair(self) -> None:
        self.check_files_open_without_a_repair()

    def test_opening_a_file_by_type_starts_no_repair_in_another_account(self) -> None:
        # An account that did not install Jotra has none of the values the MSI writes for one account.
        delete_registry_tree("HKCU", INSTALL_DIR_KEY)
        self.check_files_open_without_a_repair()

    def check_files_open_without_a_repair(self) -> None:
        for progid in OPENED_PROGIDS:
            with (
                self.subTest(progid=progid),
                tempfile.TemporaryDirectory(prefix="msi-upgrade-type-", ignore_cleanup_errors=True) as folder,
            ):
                root = pathlib.Path(get_long_path(folder))
                document = root / f"opened as {progid}.txt"
                document.write_text("check\n")
                # A data folder of its own: a config these launches leave in the usual one
                # would make the login item check's launch rewrite the login item.
                data_dir = root / "data"
                data_dir.mkdir()
                since = datetime.datetime.now(datetime.timezone.utc)
                try:
                    open_document(document, progid, data_dir)
                    opened = wait_for_opened(document)
                finally:
                    stop_processes(LAUNCHER)
                    events = read_repair_events(since)
                    messages = "\n".join(f"{event.number}: {event.message}" for event in events)
                    print(f"Windows Installer events after opening a file as {progid}:\n{messages or 'none'}", flush=True)
                self.assertEqual(events, [], f"opening a file as {progid} made Windows Installer report:\n{messages}")
                self.assertTrue(opened, f"no {LAUNCHER} started with {document} within {LAUNCH_TIMEOUT:.0f}s")

    def test_the_start_menu_shortcut_carries_the_new_name(self) -> None:
        programs = get_start_menu_dir()
        shortcut = programs / PRODUCT / SHORTCUT
        self.assertTrue(shortcut.is_file(), f"no {shortcut}; Start Menu folders: {sorted(p.name for p in programs.iterdir())}")
        target = read_shortcut_target(shortcut)
        self.assertEqual(
            normalize_dir(target),
            normalize_dir(str(pathlib.PureWindowsPath(self.install_dir, LAUNCHER))),
            f"{shortcut} points at {target}",
        )
        self.assertFalse((programs / LEGACY_PRODUCT).exists(), f"{programs / LEGACY_PRODUCT} is still there")

    def test_the_desktop_shortcut_carries_the_new_name(self) -> None:
        self.assertTrue(self.legacy_desktop_shortcuts, "the previous release left no desktop shortcut to carry over")
        self.assertEqual(find_desktop_shortcuts(LEGACY_SHORTCUT), [], "the old desktop shortcut is still there")
        current = find_desktop_shortcuts(SHORTCUT)
        self.assertTrue(current, f"no {SHORTCUT} on {[str(d) for d in get_desktop_dirs()]} after the upgrade")
        target = read_shortcut_target(current[0])
        self.assertEqual(
            normalize_dir(target),
            normalize_dir(str(pathlib.PureWindowsPath(self.install_dir, LAUNCHER))),
            f"{current[0]} points at {target}",
        )

    def test_the_login_item_moves_to_the_new_name_and_keeps_its_state(self) -> None:
        started = start_process([str(pathlib.Path(self.install_dir, LAUNCHER))])
        try:
            deadline = time.monotonic() + LAUNCH_TIMEOUT
            while time.monotonic() < deadline:
                if read_registry_value("HKCU", RUN_KEY, LEGACY_PRODUCT) is None:
                    break
                time.sleep(1)
        finally:
            started.stop()
        current = read_registry_value("HKCU", RUN_KEY, PRODUCT)
        legacy = read_registry_value("HKCU", RUN_KEY, LEGACY_PRODUCT)
        self.assertIsNone(legacy, f"Run\\{LEGACY_PRODUCT} is still {legacy!r} {LAUNCH_TIMEOUT:.0f}s after launch")
        self.assertEqual(current, self.legacy_command, f"Run\\{PRODUCT} after launch: {current!r}")
        approval = read_registry_value("HKCU", STARTUP_APPROVED_KEY, PRODUCT)
        self.assertEqual(approval, SEEDED_APPROVAL, f"StartupApproved\\Run\\{PRODUCT}: {approval!r}")
        legacy_approval = read_registry_value("HKCU", STARTUP_APPROVED_KEY, LEGACY_PRODUCT)
        self.assertIsNone(legacy_approval, f"StartupApproved\\Run\\{LEGACY_PRODUCT} is still {legacy_approval!r}")

    def test_both_url_protocols_open_the_new_launcher(self) -> None:
        expected = normalize_dir(str(pathlib.PureWindowsPath(self.install_dir, LAUNCHER)))
        for protocol in PROTOCOLS:
            with self.subTest(protocol=protocol):
                key = rf"{CLASSES_KEY}\{protocol}"
                marker = read_registry_value("HKLM", key, "URL Protocol")
                self.assertEqual(marker, "", f"HKLM\\{key} URL Protocol: {marker!r}")
                command = read_registry_value("HKLM", rf"{key}\shell\open\command", "")
                target = get_open_command_target(command)
                self.assertEqual(
                    normalize_dir(target), expected, f"HKLM\\{key}\\shell\\open\\command is {command!r}, which opens {target}"
                )

    def test_the_legacy_progids_open_the_new_launcher(self) -> None:
        expected = open_command(self.install_dir)
        wrong = {}
        for extension in read_progid_extensions():
            key = rf"{CLASSES_KEY}\Writ.{extension}\shell\open\command"
            command = read_registry_value("HKLM", key, "")
            if command != expected:
                wrong[f"Writ.{extension}"] = command
        self.assertEqual(wrong, {}, f"ProgIds whose open command is not {expected}")

    def test_the_legacy_launcher_starts_jotra_with_its_arguments(self) -> None:
        stop_processes(LAUNCHER)
        with tempfile.TemporaryDirectory(prefix="msi-upgrade-open-", ignore_cleanup_errors=True) as folder:
            document = pathlib.Path(folder, "opened by the legacy launcher.md")
            document.write_text("# check\n")
            try:
                result = run_command(
                    str(pathlib.Path(self.install_dir, LEGACY_LAUNCHER)), str(document), timeout=LEGACY_LAUNCHER_TIMEOUT
                )
                self.assertEqual(result.returncode, 0, f"{LEGACY_LAUNCHER} {document}: {result.stdout}{result.stderr}")
                expected = normalize_dir(str(pathlib.Path(self.install_dir, LAUNCHER)))
                deadline = time.monotonic() + LAUNCH_TIMEOUT
                started: list[dict[str, object]] = []
                while time.monotonic() < deadline:
                    started = [p for p in list_processes(LAUNCHER) if normalize_dir(str(p.get("ExecutablePath") or "")) == expected]
                    if started:
                        break
                    time.sleep(1)
                self.assertTrue(started, f"no {expected} started by {LEGACY_LAUNCHER} within {LAUNCH_TIMEOUT:.0f}s; running: {list_processes(LAUNCHER)}")
                self.assertTrue(
                    any(str(document) in str(p.get("CommandLine") or "") for p in started),
                    f"{LAUNCHER} started without {document}: {started}",
                )
            finally:
                stop_processes(LAUNCHER)

    def test_winget_lists_one_entry(self) -> None:
        winget = shutil.which("winget")
        if winget is None:
            self.fail("winget is not on this runner, so its listing cannot be checked")
        problem = get_winget_problem(list_winget_rows(winget))
        if problem:
            print(f"{problem}; updating the winget sources and listing again", flush=True)
            update = run_command(winget, "source", "update", "--disable-interactivity", timeout=WINGET_TIMEOUT)
            print(f"winget source update (exit {update.returncode}):\n{update.stdout}{update.stderr}", flush=True)
            problem = get_winget_problem(list_winget_rows(winget))
        self.assertIsNone(problem, problem)


class UninstallTests(unittest.TestCase):
    """Uninstalls what UpgradeTests left installed."""

    install_dir: str

    @classmethod
    def setUpClass(cls) -> None:
        require_upgrade_inputs()
        install_dir = read_install_dir()
        if install_dir is None:
            raise MsiCheckError(f"no InstallDir under {INSTALL_DIR_KEY} before the uninstall")
        cls.install_dir = install_dir
        products = get_related_products(UPGRADE_CODE)
        if len(products) != 1:
            raise MsiCheckError(f"expected one product under upgrade code {UPGRADE_CODE} to uninstall, found {products}")
        uninstall_msi(products[0], get_log_dir() / "uninstall.log")

    def test_no_legacy_progid_is_left(self) -> None:
        keys = [rf"{CLASSES_KEY}\{LEGACY_PRODUCT}.{extension}" for extension in read_progid_extensions()]
        left = [key for key in keys if registry_key_exists("HKLM", key)]
        self.assertEqual(left, [], "ProgId keys still under HKLM after the uninstall")

    def test_no_url_protocol_is_left(self) -> None:
        keys = [rf"{CLASSES_KEY}\{protocol}" for protocol in PROTOCOLS]
        left = [key for key in keys if registry_key_exists("HKLM", key)]
        self.assertEqual(left, [], "protocol keys still under HKLM after the uninstall")

    def test_apps_and_features_lists_no_entry(self) -> None:
        self.assertEqual(list_uninstall_entries(), [], "Apps and Features entries after the uninstall")

    def test_the_path_key_is_gone(self) -> None:
        self.assertIsNone(read_registry_value("HKLM", COMMAND_KEY, "OnPath"))

    def test_the_install_folder_is_off_the_path(self) -> None:
        entries = read_path_entries()
        self.assertNotIn(
            normalize_dir(self.install_dir),
            [normalize_dir(entry) for entry in entries],
            f"PATH in the registry after the uninstall: {entries}",
        )


def load_tests(loader: unittest.TestLoader, tests: unittest.TestSuite, pattern: str | None) -> unittest.TestSuite:
    """The classes in running order; by name, as they load otherwise, the uninstall would come before the upgrade."""
    return unittest.TestSuite(loader.loadTestsFromTestCase(case) for case in (ParseTests, UpgradeTests, UninstallTests))


def build_suite() -> unittest.TestSuite:
    return unittest.TestLoader().loadTestsFromModule(sys.modules[__name__])


def main() -> int:
    prepare_output_streams()
    result = unittest.TextTestRunner(verbosity=2, resultclass=ImmediateTextResult).run(build_suite())
    for test, reason in result.skipped:
        print(f"skipped {test}: {reason}", file=sys.stderr)
    return 0 if result.wasSuccessful() and not result.skipped else 1


if __name__ == "__main__":
    sys.exit(main())
