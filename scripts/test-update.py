"""Offline card-level tests. Run with python3 scripts/test-update.py [sh|dash]."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile

REPO = Path(__file__).resolve().parents[1]
INSTALLER = REPO / "static/.allium/scripts/orbitos-update.sh"
PUBLISHER = REPO / "scripts/make-update.sh"
SHELL = sys.argv.pop(1) if len(sys.argv) > 1 else "sh"
BIN = ".allium/bin/"
CORE = "RetroArch/.retroarch/cores/demo_libretro.so"
SAVE = "Saves/CurrentProfile/saves/game.srm"
STATE = "Saves/CurrentProfile/states/Demo/game.state"
OLD = {BIN + "launcher": b"old", BIN + "alliumd": b"#!/bin/sh\nexec old\n"}
NEW = {BIN + "launcher": b'#!/bin/sh\ncat "$ROOT/.allium/version.txt"\n',
       BIN + "alliumd": b'#!/bin/sh\nexec "$ROOT/.allium/bin/alliumd.optim-123456789abc"\n',
       BIN + "alliumd.optim-123456789abc": b'#!/bin/sh\nexec "$ROOT/.allium/bin/launcher"\n',
       ".allium/version.txt": b"2.0.0\n"}


def populate(root, files):
    for name, data in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def contents(root, names):
    return {name: (root / name).read_bytes() for name in names if (root / name).is_file()}


class Update(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.work = Path(temp.name)
        self.root = self.work / "card"
        self.archive = self.work / "orbitos-update.zip"
        populate(self.root, OLD)
        populate(self.work / "build", NEW)
        # A host-wide sync would flush unrelated builds hundreds of times.
        self.bin = self.work / "bin"
        self.bin.mkdir()
        (self.bin / "sync").write_text("#!/bin/sh\nexit 0\n")
        (self.bin / "sync").chmod(0o755)
        self.env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", ROOT=str(self.root), BATTERY="80", CHARGING="0",
                        INSTALLED_VERSION="1.0.0")
        subprocess.run([PUBLISHER, "os", self.work / "build", "2.0.0", self.archive],
                       check=True, env=self.env, stdout=subprocess.PIPE)

    def run_card(self, *args, fail=False, **env):
        result = subprocess.run([SHELL, INSTALLER, *args], env={**self.env, **env},
                                capture_output=True, text=True)
        if fail:
            self.assertNotEqual(result.returncode, 0)
            return result.stderr
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_os_install_start_confirm(self):
        original = self.archive.read_bytes()
        subprocess.run([PUBLISHER, "os", self.work / "build", "2.0.0", self.archive],
                       check=True, env=self.env, stdout=subprocess.PIPE)
        self.assertEqual(original, self.archive.read_bytes())
        self.run_card("apply", self.archive)
        self.run_card("boot")
        self.assertEqual(contents(self.root, NEW), NEW)
        startup = subprocess.check_output([self.root / BIN / "alliumd"],env=self.env)
        self.assertEqual(startup, b"2.0.0\n")
        self.run_card("confirm")
        self.run_card("boot")
        self.assertEqual(contents(self.root, NEW), NEW)

    def test_failed_start(self):
        self.run_card("apply", self.archive)
        self.run_card("boot")
        self.run_card("boot")
        self.assertEqual(contents(self.root, NEW), OLD)
        notice = self.root / ".orbitos-update/undone"
        self.assertEqual(notice.read_text().split(), ["orbitos", "2.0.0", "1.0.0"])
        self.run_card("apply", self.archive)
        self.run_card("boot")
        self.run_card("confirm")
        self.assertFalse(notice.exists())

    def test_go_back(self):
        self.run_card("apply", self.archive)
        self.run_card("boot")
        self.run_card("confirm")
        self.run_card("goback", "orbitos")
        self.run_card("boot")
        self.assertEqual(contents(self.root, NEW), OLD)

    def test_power_cut_every_operation(self):
        # Interpose on every mutating utility, including journal writes. SIGKILL
        # leaves no opportunity for a shell exit handler to simulate recovery.
        tools = self.work / "tools"
        tools.mkdir()
        for command in "mv cp rm mkdir rmdir unzip sync chmod tee tail".split():
            wrapper = tools / command
            real = self.bin / command if command == "sync" else shutil.which(command)
            wrapper.write_text(f"""#!/bin/sh
{real} "$@" || exit 1
echo x >> "$COUNT"
if [ "$(wc -l < "$COUNT")" -eq "$CUT" ]; then kill -9 "$PPID"; fi
""")
            wrapper.chmod(0o755)
        count = self.work / "count"

        def interrupt(args, setup, check, **env):
            cut = 1
            while True:
                shutil.rmtree(self.root)
                setup()
                count.write_text("")
                result = subprocess.run([SHELL, INSTALLER, *args],
                                        env=dict(self.env, COUNT=str(count), CUT=str(cut),
                                                 PATH=f"{tools}:{self.env['PATH']}", **env),
                                        capture_output=True)
                self.run_card("boot")
                check(cut, result.returncode == 0)
                if result.returncode == 0:
                    break
                self.assertEqual(result.returncode, -9, (cut, args, result.stderr))
                cut += 1
            print(f"{SHELL}: {args[0]} recovered after {cut - 1} interrupted file operations", flush=True)

        def check_os(cut, complete):
            self.assertIn(contents(self.root, NEW), [NEW] if complete else [OLD, NEW], cut)

        interrupt(["apply", self.archive], lambda: populate(self.root, OLD), check_os)
        self.emulator()
        other = STATE.replace("game", "unchanged")
        old = {other: b"original", SAVE: b"save", STATE: b"state", STATE + "1.png": b"picture"}
        new = {other: b"changed", SAVE: b"progress", STATE: b"new", STATE + ".auto": b"auto"}
        slot = self.root / ".orbitos-update/demo"

        def check_files(files, cut):
            for path, data in files.items():
                copies = [self.root / path, *slot.glob("saves-*/" + path)]
                self.assertIn(data, [p.read_bytes() for p in copies if p.is_file()], (path, cut))

        def check_apply(cut, complete):
            check_files(old, cut)
            self.assertFalse((slot / "preparing/copy").exists(), cut)
            core = (self.root / CORE).read_bytes()
            self.assertIn(core, [b"new core"] if complete else [b"old core", b"new core"])
            self.assertEqual(contents(self.root, old), old if core == b"old core" else {SAVE: b"save"}, cut)

        interrupt(["apply", self.archive], lambda: populate(self.root, {CORE: b"old core", **old}),
                  check_apply, STATES_COMPATIBLE="0")
        populate(self.root, new)
        card = self.work / "tried"
        shutil.copytree(self.root, card)

        def check_restore(cut, complete):
            check_files(old, cut)
            check_files(new, cut)
            self.assertEqual(contents(self.root, [CORE, SAVE, STATE, other, STATE + "1.png", STATE + ".auto"]),
                             {CORE: b"old core", SAVE: b"progress", other: b"original"}, cut)
            self.assertEqual(len(list(slot.glob("saves-*"))), 2, cut)
            self.assertIn("demo", (slot.parent / "undone").read_text())

        interrupt(["boot"], lambda: shutil.copytree(card, self.root), check_restore)

    def test_rollback_survives_another_cut(self):
        self.run_card("apply", self.archive)
        self.run_card("boot")
        # A second boot rolls back. Cut during that recovery after the first rename.
        tool = self.bin / "mv"
        tool.write_text(f"""#!/bin/sh
{shutil.which("mv")} "$@" || exit 1
kill -9 "$PPID"
""")
        tool.chmod(0o755)
        result = subprocess.run([SHELL, INSTALLER, "boot"], env=self.env, capture_output=True)
        self.assertEqual(result.returncode, -9)
        tool.unlink()
        self.run_card("boot")
        self.assertEqual(contents(self.root, NEW), OLD)

    def test_only_one_previous_version(self):
        self.run_card("apply", self.archive)
        self.run_card("boot")
        self.run_card("confirm")
        populate(self.work / "build", {BIN + "launcher": b"next"})
        subprocess.run([PUBLISHER, "os", self.work / "build", "3.0.0", self.archive],
                       check=True, env=self.env, stdout=subprocess.PIPE)
        self.run_card("apply", self.archive, INSTALLED_VERSION="2.0.0")
        self.run_card("boot")
        self.run_card("confirm")
        self.run_card("goback", "orbitos")
        self.assertEqual(contents(self.root, NEW), NEW)
        self.run_card("goback", "orbitos", fail=True)

    def emulator(self):
        core = self.work / "demo_libretro.so"
        core.write_bytes(b"new core")
        populate(self.root, {CORE: b"old core", STATE: b"state", SAVE: b"save"})
        subprocess.run([PUBLISHER, "emulator", core, "2.0.0", self.archive],
                       check=True, env=self.env, stdout=subprocess.PIPE)

    def test_emulator_backup_and_restore(self):
        self.emulator()
        self.run_card("apply", self.archive, fail=True, CORE_SHA="0" * 64)
        self.assertEqual((self.root / CORE).read_bytes(), b"old core")
        self.run_card("apply", self.archive, STATE_DIRS="Saves/CurrentProfile/states/Demo")
        self.assertEqual((self.root / CORE).read_bytes(), b"new core")
        self.run_card("boot")
        self.run_card("confirm")
        populate(self.root, {STATE: b"new state", SAVE: b"new save"})
        self.run_card("goback", "demo")
        self.assertEqual(contents(self.root, [CORE, SAVE, STATE]),
                         {CORE: b"old core", SAVE: b"new save", STATE: b"new state"})
        backups = self.root / ".orbitos-update/demo"
        for path, data in [(SAVE, b"new save"), (STATE, b"new state")]:
            self.assertIn(data, [p.read_bytes() for p in backups.glob("saves-*/" + path)])

    def test_emulator_failed_start_preserves_new_saves(self):
        core = self.work / "demo_libretro.so"
        core.write_bytes(b"new core")
        populate(self.root, {CORE: b"old core", STATE: b"old state", SAVE: b"old save"})
        subprocess.run([PUBLISHER, "emulator", core, "2.0.0", self.archive],
                       check=True, env=self.env, stdout=subprocess.PIPE)
        self.run_card("apply", self.archive)
        self.run_card("boot")
        populate(self.root, {SAVE: b"new save", STATE: b"new state"})
        self.run_card("boot")
        self.assertEqual(contents(self.root, [CORE, SAVE, STATE]),
                         {CORE: b"old core", SAVE: b"new save", STATE: b"new state"})
        backups = self.root / ".orbitos-update/demo"
        self.assertIn(b"new state", [f.read_bytes() for f in backups.glob("saves-*/" + STATE)])
        self.assertIn(b"new save", [f.read_bytes() for f in backups.glob("saves-*/" + SAVE)])

    def test_incompatible_states_follow_progress(self):
        self.emulator()
        other = STATE.replace("game", "L'été [!] + & ,")
        fresh = STATE.replace("game", "fresh")
        outside = STATE.replace("Demo", "Other")
        states = {STATE: b"old", STATE + "1": b"slot", STATE + ".auto.png": b"image",
                  other + ".auto": b"other", other + ".png": b"pic", fresh: b"fresh", outside: b"keep"}
        populate(self.root, states)
        self.run_card("apply", self.archive, STATES_COMPATIBLE="0", STATE_DIRS=str(Path(STATE).parent))
        self.assertEqual(contents(self.root, states), {outside: b"keep"})
        self.run_card("boot")
        self.run_card("confirm")
        populate(self.root, {SAVE: b"later", SAVE.replace("game", "fresh"): b"first",
                             STATE: b"new", other + "2": b"slot 2"})
        self.run_card("goback", "demo")
        self.assertEqual(contents(self.root, [*states, SAVE, other + "2"]),
                         {SAVE: b"later", other + ".auto": b"other", other + ".png": b"pic",
                          outside: b"keep"})

    def test_snapshot_space_and_cleanup(self):
        self.emulator()
        slot = self.root / ".orbitos-update/demo"
        populate(self.root, {SAVE: b"x" * 65536})
        self.assertIn("space", self.run_card("apply", self.archive, FREE_KB="102410", fail=True))
        tool = self.bin / "cp"
        tool.write_text(f'#!/bin/sh\n{shutil.which("cp")} "$@" || exit 1\nexit 1\n')
        tool.chmod(0o755)
        self.run_card("apply", self.archive, fail=True)
        tool.unlink()
        self.assertFalse(list(slot.rglob("saves-*")))
        self.assertFalse((slot / "preparing").exists())
        self.run_card("apply", self.archive, STATES_COMPATIBLE="0")
        self.run_card("boot")
        populate(self.root, {STATE: b"latest"})
        self.run_card("boot", FREE_KB="1")
        self.assertEqual(contents(self.root, [CORE, STATE]), {CORE: b"old core", STATE: b"latest"})
        self.run_card("apply", self.archive, STATES_COMPATIBLE="0")
        self.run_card("boot")
        self.run_card("confirm")
        self.run_card("goback", "demo", FREE_KB="1", fail=True)
        self.assertEqual((self.root / CORE).read_bytes(), b"new core")

    def test_retry_go_back_after_restoring_one_state(self):
        self.emulator()
        self.run_card("apply", self.archive, STATES_COMPATIBLE="0")
        self.run_card("boot")
        self.run_card("confirm")
        populate(self.root, {STATE: b"new state"})
        tool = self.bin / "mv"
        tool.write_text(f"""#!/bin/sh
{shutil.which("mv")} "$@" || exit 1
case "$*" in *journal/state*) kill -9 "$PPID" ;; esac
""")
        tool.chmod(0o755)
        result = subprocess.run([SHELL, INSTALLER, "goback", "demo"], env=self.env, capture_output=True)
        self.assertEqual(result.returncode, -9)
        tool.unlink()
        self.assertEqual((self.root / STATE).read_bytes(), b"state")
        populate(self.root, {STATE + "2": b"after cut"})
        self.run_card("goback", "demo")
        self.assertEqual(contents(self.root, [CORE, STATE, STATE + "2"]),
                         {CORE: b"old core", STATE: b"state", STATE + "2": b"after cut"})
        backups = self.root / ".orbitos-update/demo"
        self.assertIn(b"new state", [f.read_bytes() for f in backups.glob("saves-*/" + STATE)])
        self.assertFalse((backups.parent / "undone").exists())

    def test_boot_discards_unpublished_copy(self):
        self.emulator()
        slot = self.root / ".orbitos-update/demo"
        populate(slot / "preparing/copy", {SAVE: b"partial"})
        self.run_card("boot")
        self.assertFalse((slot / "preparing/copy").exists())
        self.assertEqual((self.root / SAVE).read_bytes(), b"save")

    def test_prune_only_on_confirmation(self):
        self.emulator()
        slot = self.root / ".orbitos-update/demo"
        for index in range(4):
            self.run_card("apply", self.archive)
            self.run_card("boot")
            self.assertEqual(len(list(slot.glob("saves-*"))), min(index, 2) + 1)
            self.run_card("confirm")
            self.assertEqual(len(list(slot.glob("saves-*"))), min(index + 1, 2))
            self.assertTrue((slot / (slot / "journal/snapshot").read_text().strip()).is_dir())

    def test_failures_leave_live_files_alone(self):
        for env, msg in [({"BATTERY": "29"}, "battery"), ({"FREE_KB": "1"}, "space")]:
            self.assertIn(msg, self.run_card("apply", self.archive, fail=True, **env).lower())
            self.assertEqual(contents(self.root, NEW), OLD)
        self.run_card("apply", self.archive, fail=True, EXPECTED="os:orbitos:3.0.0")
        self.assertEqual(contents(self.root, NEW), OLD)
        data = self.archive.read_bytes()
        self.archive.write_bytes(data[:-50])
        self.run_card("apply", self.archive, fail=True)
        self.assertEqual(contents(self.root, NEW), OLD)
        with zipfile.ZipFile(self.archive, "w") as z:
            z.writestr("manifest.tsv", "1\tos\torbitos\t2.0.0\n" + "0"*64 + "\t" + BIN + "launcher\n")
            z.writestr("files/" + BIN + "launcher", b"corrupt")
        self.run_card("apply", self.archive, fail=True)
        self.assertEqual(contents(self.root, NEW), OLD)

    def test_protected_paths(self):
        (self.root / ".allium/bin/link").symlink_to(self.work)
        for path in ["../outside", "/absolute", "Roms/game", "Saves/file", "BIOS/file",
                     "Screenshots/file", "Themes/custom/theme.json", ".allium/state/file",
                     ".allium/x.db", ".tmp_update/updater", ".allium/scripts/orbitos-update.sh",
                     ".allium/bin/../../Saves/save", ".allium/bin/link/file", ".allium/scripts/ORBITOS-UPDATE.SH"]:
            self.run_card("allowed", "os", "orbitos", path, fail=True)
            with zipfile.ZipFile(self.archive, "w") as z:
                z.writestr("manifest.tsv", f"1\tos\torbitos\t2.0.0\n{hashlib.sha256(b'x').hexdigest()}\t{path}\n")
                z.writestr("files/" + path, b"x")
            self.run_card("apply", self.archive, fail=True)
            self.assertFalse((self.work / "file").exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
