"""Offline tests for app/deploy/vendor-lockout.sh.

Runs the script with --root against synthetic root filesystems so no host
systemd, apt, sshd, passwd or network state is touched. Run with:

    python3 -m unittest tests/test_vendor_lockout.py
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tarfile
import tempfile
import unittest


REPO = Path(__file__).resolve().parents[1]
SCRIPT = REPO / "app" / "deploy" / "vendor-lockout.sh"


def wfile(root: Path, rel: str, content: str | bytes, mode: int = 0o644) -> Path:
    p = root / rel.lstrip("/")
    p.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(content, str):
        content = content.encode()
    p.write_bytes(content)
    p.chmod(mode)
    return p


def rmode(p: Path) -> int:
    return stat.S_IMODE(p.lstat().st_mode)


def sha256(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


class VendorLockoutTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.keys_dir = Path(tempfile.mkdtemp(prefix="lce-lockout-keys-"))
        cls.pubs: dict[str, str] = {}
        for name in ("owner", "owner2", "vendor"):
            key = cls.keys_dir / f"{name}_key"
            pub = cls.keys_dir / f"{name}_key.pub"
            setattr(cls, {"owner": "owner_pub", "owner2": "owner2_pub", "vendor": "vendor_pub"}[name], pub)
            subprocess.run(
                ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", name, "-f", str(key)],
                check=True,
            )
            cls.pubs[name] = pub.read_text().strip()
        cls.vendor_key_text = cls.pubs["vendor"]

    @classmethod
    def tearDownClass(cls) -> None:
        shutil.rmtree(cls.keys_dir, ignore_errors=True)

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="lce-lockout-test-"))
        self.root = self.tmp / "root"
        self.root.mkdir()
        # Real directory used by restore staging (pre-existing mode preserved).
        (self.root / "var/tmp").mkdir(parents=True, exist_ok=True)
        (self.root / "var/tmp").chmod(0o1777)

        wfile(self.root, "etc/os-release", 'ID=debian\nVERSION="11 (bullseye)"\nVERSION_CODENAME=bullseye\n')
        wfile(self.root, "etc/debian_version", "11.11\n")
        wfile(self.root, "usr/share/keyrings/debian-archive-keyring.gpg", b"debian-archive-keyring-test")
        wfile(self.root, "usr/share/keyrings/emaldo.gpg", b"emaldo-gpg-test")

        wfile(
            self.root,
            "etc/apt/sources.list",
            "# stock list\ndeb http://files.emaldo.com/mirrors/v2 bullseye main\n",
        )
        wfile(self.root, "etc/apt/sources.list.d/emaldo.list", "deb http://files.emaldo.com/mirrors/v2 bullseye main\n")
        wfile(
            self.root,
            "etc/apt/sources.list.d/thirdparty.list",
            "deb [signed-by=/usr/share/keyrings/thirdparty.gpg] http://example.invalid/debian bullseye main\n",
        )
        wfile(
            self.root,
            "etc/apt/preferences.d/emaldo-pref",
            "Package: *\nPin: origin files.emaldo.com\nPin-Priority: 1001\n",
        )
        wfile(self.root, "etc/apt/preferences.d/keep-pref", "Package: openssh-server\nPin: release n=bullseye\n")
        wfile(self.root, "etc/apt/auth.conf.d/emaldo-auth", "machine files.emaldo.com login x password y\n")
        wfile(self.root, "etc/apt/trusted.gpg.d/emaldo.gpg", b"trusted-emaldo")

        wfile(self.root, "etc/crontab", "SHELL=/bin/sh\n25 6 * * * root test -x /usr/sbin/cron && run-parts /etc/cron.daily\n")
        for name in ["upgrade", "downgrade", "check"]:
            wfile(
                self.root,
                f"usr/bin/rootfsd-{name}",
                f"#!/bin/bash\n# /usr/bin/rootfsd-{name}\nexit 0\n",
                0o755,
            )
        (self.root / "etc/cron.daily").mkdir(parents=True, exist_ok=True)
        (self.root / "etc/cron.daily/rootfsd-upgrade").symlink_to("/usr/bin/rootfsd-upgrade")
        wfile(self.root, "etc/cron.daily/logrotate", "#!/bin/sh\n/usr/sbin/logrotate /etc/logrotate.conf\n", 0o755)
        wfile(self.root, "etc/cron.daily/dpkg", "#!/bin/sh\n# stock dpkg backup\ncp /var/lib/dpkg/status /var/backups/dpkg.status.0\n", 0o755)
        wfile(self.root, "etc/cron.d/vendor-extra", "# custom job\n/usr/bin/run-parts-rootfsd --rootfsd-upgrade-now\n", 0o755)
        wfile(self.root, "etc/cron.d/keep-cron", "17 3 * * * root /usr/local/sbin/custom-backup\n")
        for name in ["check", "common", "upgrade", "downgrade"]:
            wfile(self.root, f"opt/emaldo/release/rootfsd-{name}", f"#!/bin/bash\n# {name}\nexit 0\n", 0o755)
        wfile(self.root, "opt/emaldo/release/version_rootfs", "1.2.1\n")
        wfile(self.root, "opt/emaldo/release/release.info", "rootfs info\n")
        wfile(self.root, "opt/emaldo/info/device.info", "module metadata\n")
        wfile(self.root, "opt/emaldo/device_type", "v2\n")
        # Recovery mirror tarball under /opt/emaldo is not an executable script;
        # leave it for full-backup/vendor recovery rather than deleting data.
        wfile(self.root, "opt/emaldo/release/mirror-mirrors_1.2_20260101.tar.gz", b"mirror-recovery")
        wfile(self.root, "usr/bin/rootfs-manager", "#!/bin/sh\nopkg update\n", 0o755)
        wfile(self.root, "etc/opkg/opkg.conf", "src/gz all https://files.emaldo.com/opkg-repo/iot\n")

        for b in ["app", "monitor", "monitor-dog", "ota"]:
            wfile(self.root, f"root/bin/{b}", f"#!/bin/sh\n# vendor {b} ELF placeholder\nexit 0\n", 0o755)
        wfile(self.root, "root/bin/monitor.disabled", "#!/bin/sh\n# old renamed monitor\n", 0o755)
        wfile(self.root, "root/bin/monitor-dog.disabled", "#!/bin/sh\n# old renamed dog\n", 0o755)
        for keep in ["networks", "mcu_driver.ko", "cabinet", "invdatatracker"]:
            wfile(self.root, f"root/bin/{keep}", f"KEEP-{keep}\n", 0o755 if keep != "mcu_driver.ko" else 0o644)

        rc_local = (
            "#!/bin/sh\n"
            "insmod /root/bin/mcu_driver.ko\n"
            'if [ ! -f /etc/systemd/system/monitor.service ]; then\n'
            "    /root/bin/monitor --fallback &\n"
            "fi\n"
            "/root/bin/monitor-dog --supervise &\n"
            "# /root/bin/app comment line stays untouched\n"
            "exec /usr/sbin/sshd -D &\n"
            "exit 0\n"
        )
        wfile(self.root, "etc/rc.local", rc_local, 0o755)

        # Units: /etc and /lib locations, ExecStart-matched custom unit, lce units with
        # Conflicts=monitor.service (must NOT be mistaken for vendor units).
        wfile(self.root, "etc/systemd/system/monitor.service", "[Service]\nExecStart=/root/bin/monitor\n", 0o644)
        wfile(self.root, "etc/systemd/system/monitor-dog.service", "[Service]\nExecStart=/root/bin/monitor-dog\n", 0o644)
        wfile(
            self.root,
            "etc/systemd/system/emaldo-access.service",
            "[Service]\nExecStart=/usr/bin/ssh -N -R 12345:127.0.0.1:59282 root@203.0.113.9\nRestart=always\n",
            0o644,
        )
        wfile(
            self.root,
            "lib/systemd/system/vendor-custom.service",
            "[Unit]\nDescription=custom\n[Service]\nExecStart=/root/bin/app --custom\n",
            0o644,
        )
        wfile(self.root, "run/systemd/system/dc-a1b2c3.service", "[Service]\nExecStart=/usr/bin/ssh -R 1:127.0.0.1:59282 x\n")
        wfile(
            self.root,
            "etc/systemd/system/lce-driver.service",
            "[Unit]\nConflicts=lce.service monitor.service monitor-dog.service\n[Service]\nExecStart=/root/emaldo-local/lce driver\n",
        )
        wfile(self.root, "etc/systemd/system/lce.service", "[Service]\nExecStart=/root/emaldo-local/lce run\n")
        wfile(self.root, "etc/systemd/system/net-helper.service", "[Service]\nExecStart=/usr/sbin/sshd -D\n")
        wants = self.root / "etc/systemd/system/multi-user.target.wants"
        wants.mkdir(parents=True, exist_ok=True)
        for u in ["monitor.service", "monitor-dog.service", "emaldo-access.service", "vendor-custom.service", "lce-driver.service"]:
            (wants / u).symlink_to(f"../{u}")

        # Accounts: two GECOS diag users, one emaldodiag-like via sudoers name,
        # one ordinary user with same uid range (must not be touched).
        passwd = (
            "root:x:0:0:root:/root:/bin/bash\n"
            "daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin\n"
            "emaldodiag:x:1000:1000:diagchan_managed:/home/emaldodiag:/bin/bash\n"
            "diag2:x:1001:1001:diagchan_managed:/home/diag2:/bin/zsh\n"
            "supportx:x:1002:1002:Support:/home/supportx:/bin/bash\n"
            "alice:x:1003:1003:Alice User:/home/alice:/bin/bash\n"
        )
        shadow = (
            "root:$6$root-hash:19000:0:99999:7:::\n"
            "daemon:*:19000:0:99999:7:::\n"
            "emaldodiag:$6$diag-hash:19000:0:99999:7:::\n"
            "diag2:!$6$already:19000:0:99999:7:::\n"
            "supportx:$6$sup-hash:19000:0:99999:7:::\n"
            "alice:$6$alice-hash:19000:0:99999:7:::\n"
        )
        wfile(self.root, "etc/passwd", passwd, 0o644)
        wfile(self.root, "etc/shadow", shadow, 0o640)
        wfile(self.root, "etc/sudoers", "root ALL=(ALL:ALL) ALL\n", 0o440)
        wfile(self.root, "etc/sudoers.d/diagchan-emaldodiag", "emaldodiag ALL=(ALL) NOPASSWD:ALL\n", 0o440)
        wfile(self.root, "etc/sudoers.d/diagchan-supportx", "supportx ALL=(ALL) NOPASSWD:ALL\n", 0o440)
        wfile(self.root, "etc/sudoers.d/alice", "alice ALL=(ALL) ALL\n", 0o440)
        for u in ["emaldodiag", "diag2", "supportx", "alice"]:
            key = self.pubs["vendor"] if u != "alice" else self.pubs["owner2"]
            wfile(self.root, f"home/{u}/.ssh/authorized_keys", key + "\n", 0o600)

        # Root authorized_keys: vendor key first, then owner1 with options prefix, then owner2.
        vendor_line = self.pubs["vendor"] + " vendor-line"
        owner1_line = "restrict " + self.pubs["owner"] + " owner1-with-options"
        owner2_line = self.pubs["owner2"] + " owner2-line"
        wfile(self.root, "root/.ssh/authorized_keys", f"{vendor_line}\n{owner1_line}\n{owner2_line}\n", 0o600)
        wfile(self.root, "etc/ssh/sshd_config", "Port 59282\nPermitRootLogin yes\nPasswordAuthentication no\n", 0o600)
        wfile(self.root, "etc/hosts", "127.0.0.1 localhost\n# >>> emaldo-local (managed) >>>\n10.0.0.5 api.emaldo.com\n# <<< emaldo-local (managed) <<<\n")

        # Dpkg status and maintainer scripts (including multiarch-style filename and
        # non-iot package owning rootfsd scripts, and .list mentioning rc.local/mcu).
        status_text = (
            "Package: iot-v2-release\nStatus: install ok installed\nVersion: 1.3.1\n\n"
            "Package: iot-v2-mcu:armhf\nStatus: install ok installed\nVersion: 1.0.6\n\n"
            "Package: iot-v2-old\nStatus: deinstall ok config-files\nVersion: 1.0.0\n\n"
            "Package: openssh-server\nStatus: install ok installed\nVersion: 1:8.4\n\n"
            "Package: custom-rootfs-pkg\nStatus: install ok installed\nVersion: 1.0\n\n"
        )
        wfile(self.root, "var/lib/dpkg/status", status_text)
        for pkg in ["iot-v2-release", "iot-v2-mcu:armhf", "custom-rootfs-pkg"]:
            wfile(self.root, f"var/lib/dpkg/info/{pkg}.postinst", f"#!/bin/sh\necho VENDOR-{pkg}-postinst\n", 0o755)
            wfile(self.root, f"var/lib/dpkg/info/{pkg}.prerm", "#!/bin/sh\necho prerm\n", 0o755)
            wfile(self.root, f"var/lib/dpkg/info/{pkg}.triggers", "interest trigger-x\n", 0o644)
        wfile(
            self.root,
            "var/lib/dpkg/info/custom-rootfs-pkg.list",
            "/opt/emaldo/release/rootfsd-upgrade\n/etc/rc.local\n/root/bin/mcu_driver.ko\n",
        )
        wfile(self.root, "var/lib/dpkg/info/iot-v2-release.list", "/etc/cron.daily/rootfsd-upgrade\n/etc/rc.local\n")
        wfile(self.root, "var/lib/dpkg/info/openssh-server.postinst", "#!/bin/sh\necho ssh-postinst\n", 0o755)

        # Cached .deb in apt cache: script currently leaves caches alone (test invariant).
        wfile(self.root, "var/cache/apt/archives/keep-generic.deb", b"deb")

        # MCU loaded version for informational check.
        wfile(self.root, "sys/module/mcu_driver/version", "1.0.4\n")
        wfile(self.root, "sys/module/mcu_driver/srcversion", "LOADEDSRC\n")

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_script(self, *args: str, check: bool = True, env: dict | None = None) -> subprocess.CompletedProcess:
        full_env = os.environ.copy()
        if env:
            full_env.update({k: str(v) for k, v in env.items()})
        res = subprocess.run(
            ["sh", str(SCRIPT), *[str(a) for a in args], "--root", str(self.root)],
            capture_output=True,
            text=True,
            env=full_env,
            timeout=60,
        )
        if check and res.returncode != 0:
            self.fail(f"script failed rc={res.returncode}\nargs={args}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}")
        return res

    def apply(self, *extra: str) -> Path:
        self.run_script("apply", "--yes", "--keep-pubkey", self.owner_pub, *extra)
        backups = sorted((self.root / "root/emaldo-local/backups").glob("vendor-lockout-*"))
        self.assertTrue(backups)
        return backups[-1]

    def latest_backup(self) -> Path:
        return sorted((self.root / "root/emaldo-local/backups").glob("vendor-lockout-*"))[-1]

    def status(self, check: bool = False, env: dict | None = None):
        return self.run_script("status", check=check, env=env)

    def make_full_rootfs_tar(self) -> Path:
        archive = self.tmp / "device-rootfs.tar"
        # Leading ./ member names (same shape as tar -C / . from docs).
        subprocess.run(["tar", "-cf", str(archive), "-C", str(self.root), "."], check=True)
        return archive

    def non_backup_files(self) -> dict[str, tuple[str, bytes | str, int]]:
        out = {}
        root = self.root
        for dirpath, dirnames, filenames in os.walk(root):
            rel_dir = Path(dirpath).relative_to(root).as_posix()
            # Exclude backup artifacts created by lockout itself.
            rel_parts = rel_dir.split("/")
            if len(rel_parts) >= 4 and rel_parts[:3] == ["root", "emaldo-local", "backups"] and rel_parts[3].startswith("vendor-lockout-"):
                dirnames[:] = []
                continue
            for name in list(dirnames):
                p = Path(dirpath) / name
                if p.is_symlink():
                    dirnames.remove(name)
                    rp = p.relative_to(root).as_posix()
                    if not rp.startswith("root/emaldo-local/backups/"):
                        out[rp] = ("symlink", os.readlink(p), 0)
            for name in filenames:
                p = Path(dirpath) / name
                rp = p.relative_to(root).as_posix()
                if rp.startswith("root/emaldo-local/backups/"):
                    continue
                if p.is_symlink():
                    out[rp] = ("symlink", os.readlink(p), 0)
                else:
                    out[rp] = ("file", p.read_bytes(), rmode(p))
        return out

    # ---- tests ------------------------------------------------------------

    def test_apply_switches_debian_sources_and_removes_vendor_control(self):
        self.run_script("status", check=False)  # status on unlocked stock fails (below explicit)
        self.assertEqual(self.status(check=False).returncode, 1)
        before = self.non_backup_files()

        bdir = self.apply()
        # Status passes after apply.
        res = self.status(check=True)
        self.assertIn("status OK", res.stdout)

        # Official Debian sources with explicit key pinning and zero emaldo.
        sl = (self.root / "etc/apt/sources.list").read_text()
        self.assertIn("deb.debian.org/debian bullseye main contrib non-free", sl)
        self.assertIn("bullseye-updates", sl)
        self.assertIn("security.debian.org/debian-security bullseye-security", sl)
        self.assertIn("signed-by=/usr/share/keyrings/debian-archive-keyring.gpg", sl)
        self.assertNotIn("emaldo", sl.lower())
        # Third-party and vendor active .list files removed; backups contain them.
        self.assertFalse((self.root / "etc/apt/sources.list.d/emaldo.list").exists())
        self.assertFalse((self.root / "etc/apt/sources.list.d/thirdparty.list").exists())
        self.assertIn("thirdparty", (bdir / "config-backup.tar").read_bytes().decode("latin1"))
        self.assertFalse((self.root / "usr/share/keyrings/emaldo.gpg").exists())
        self.assertFalse((self.root / "etc/apt/trusted.gpg.d/emaldo.gpg").exists())
        self.assertFalse((self.root / "etc/apt/preferences.d/emaldo-pref").exists())
        self.assertTrue((self.root / "etc/apt/preferences.d/keep-pref").exists())
        self.assertFalse((self.root / "etc/apt/auth.conf.d/emaldo-auth").exists())

        # Updater scripts and dangerous binaries deleted; non-dangerous kept.
        for rel in [
            "etc/cron.daily/rootfsd-upgrade",
            "usr/bin/rootfsd-upgrade",
            "usr/bin/rootfsd-downgrade",
            "usr/bin/rootfsd-check",
            "root/bin/monitor.disabled",
            "root/bin/monitor-dog.disabled",
            "opt/emaldo/release/rootfsd-upgrade",
            "opt/emaldo/release/rootfsd-downgrade",
            "opt/emaldo/release/rootfsd-check",
            "opt/emaldo/release/rootfsd-common",
            "usr/bin/rootfs-manager",
            "etc/opkg/opkg.conf",
            "etc/cron.d/vendor-extra",
            "root/bin/app",
            "root/bin/monitor",
            "root/bin/monitor-dog",
            "root/bin/ota",
        ]:
            self.assertFalse((self.root / rel).exists(), rel)
        self.assertFalse((self.root / "etc/cron.daily/rootfsd-upgrade").is_symlink())
        self.assertTrue((self.root / "etc/cron.daily/logrotate").exists())
        self.assertTrue((self.root / "etc/cron.daily/dpkg").exists())
        self.assertTrue((self.root / "etc/cron.d/keep-cron").exists())
        wfile(self.root, "root/bin/monitor.disabled", "#!/bin/sh\n# old renamed monitor\n", 0o755)
        wfile(self.root, "root/bin/monitor-dog.disabled", "#!/bin/sh\n# old renamed dog\n", 0o755)
        for keep in ["networks", "mcu_driver.ko", "cabinet", "invdatatracker"]:
            self.assertTrue((self.root / f"root/bin/{keep}").exists(), keep)
        self.assertTrue((self.root / "opt/emaldo/release/version_rootfs").exists())
        self.assertTrue((self.root / "opt/emaldo/info/device.info").exists())
        self.assertTrue((self.root / "opt/emaldo/release/mirror-mirrors_1.2_20260101.tar.gz").exists())

        # Units deleted including ExecStart-matched /lib custom unit and dc-*; lce kept.
        for rel in [
            "etc/systemd/system/monitor.service",
            "etc/systemd/system/monitor-dog.service",
            "etc/systemd/system/emaldo-access.service",
            "lib/systemd/system/vendor-custom.service",
            "run/systemd/system/dc-a1b2c3.service",
        ]:
            self.assertFalse((self.root / rel).exists(), rel)
        for keep in ["lce-driver.service", "lce.service", "net-helper.service"]:
            self.assertTrue((self.root / f"etc/systemd/system/{keep}").exists(), keep)
        wants = self.root / "etc/systemd/system/multi-user.target.wants"
        self.assertFalse((wants / "monitor.service").is_symlink())
        self.assertFalse((wants / "monitor-dog.service").is_symlink())
        self.assertFalse((wants / "emaldo-access.service").is_symlink())
        self.assertTrue((wants / "lce-driver.service").is_symlink())

        # rc.local neutralized directly but mcu_driver.ko line, comments, syntax intact.
        rc_text = (self.root / "etc/rc.local").read_text()
        subprocess.run(["sh", "-n", str(self.root / "etc/rc.local")], check=True)
        self.assertIn("insmod /root/bin/mcu_driver.ko", rc_text)
        self.assertIn("# /root/bin/app comment line stays untouched", rc_text)
        self.assertIn("/usr/sbin/sshd", rc_text)
        self.assertIn("lce vendor-lockout disabled: /root/bin/monitor --fallback", rc_text)
        self.assertIn("lce vendor-lockout disabled: /root/bin/monitor-dog --supervise", rc_text)
        self.assertEqual(rmode(self.root / "etc/rc.local"), 0o755)

        # Root authorized_keys keeps only selected owner1 line (options preserved).
        ak_lines = (self.root / "root/.ssh/authorized_keys").read_text().splitlines()
        self.assertEqual(ak_lines, ["restrict " + self.pubs["owner"] + " owner1-with-options"])
        self.assertEqual(rmode(self.root / "root/.ssh/authorized_keys"), 0o600)
        drop = (self.root / "etc/ssh/sshd_config.d/00-lce-takeover.conf").read_text()
        self.assertIn("PermitRootLogin prohibit-password", drop)
        self.assertIn("PasswordAuthentication no", drop)
        self.assertIn("Include /etc/ssh/sshd_config.d/*.conf", (self.root / "etc/ssh/sshd_config").read_text())

        # Hosts: own block separate from bridge block, download + cloud pinned, no dinsafer pin.
        hosts = (self.root / "etc/hosts").read_text()
        self.assertIn("# >>> emaldo-local (managed) >>>", hosts)
        self.assertIn("10.0.0.5 api.emaldo.com", hosts)
        self.assertIn("0.0.0.0 files.emaldo.com", hosts)
        self.assertIn("0.0.0.0 api.emaldo.com", hosts)
        self.assertNotIn("api.dinsafer.com", hosts)

        # Diag accounts locked + nologin; shadow modes and single '!' preserved.
        pw = {l.split(":")[0]: l.split(":") for l in (self.root / "etc/passwd").read_text().splitlines()}
        sh = {l.split(":")[0]: l.split(":") for l in (self.root / "etc/shadow").read_text().splitlines()}
        for u in ["emaldodiag", "diag2", "supportx"]:
            self.assertEqual(pw[u][6], "/usr/sbin/nologin", u)
            self.assertTrue(sh[u][1].startswith(("!", "*")), (u, sh[u][1]))
            self.assertFalse(sh[u][1].startswith("!!"), u)
        self.assertEqual(sh["diag2"][1], "!$6$already")
        self.assertEqual(pw["alice"][6], "/bin/bash")
        self.assertEqual(sh["alice"][1], "$6$alice-hash")
        self.assertFalse((self.root / "etc/sudoers.d/diagchan-emaldodiag").exists())
        self.assertFalse((self.root / "etc/sudoers.d/diagchan-supportx").exists())
        self.assertTrue((self.root / "etc/sudoers.d/alice").exists())
        for u in ["emaldodiag", "diag2", "supportx"]:
            self.assertFalse((self.root / f"home/{u}/.ssh/authorized_keys").exists())
        self.assertTrue((self.root / "home/alice/.ssh/authorized_keys").exists())
        self.assertEqual(rmode(self.root / "etc/shadow"), 0o640)

        # Maintainer scripts no-op'd and .triggers emptied; non-vendor untouched.
        for pkg in ["iot-v2-release", "iot-v2-mcu:armhf", "custom-rootfs-pkg"]:
            post = (self.root / f"var/lib/dpkg/info/{pkg}.postinst").read_text()
            self.assertIn("lce vendor-lockout: disabled maintainer script", post)
            self.assertNotIn("VENDOR-", post)
            self.assertEqual(rmode(self.root / f"var/lib/dpkg/info/{pkg}.postinst"), 0o755)
            self.assertEqual((self.root / f"var/lib/dpkg/info/{pkg}.triggers").read_text(), "")
        self.assertIn("ssh-postinst", (self.root / "var/lib/dpkg/info/openssh-server.postinst").read_text())
        # Package .list is never used to delete OS/driver files:
        self.assertTrue((self.root / "etc/rc.local").exists())
        self.assertTrue((self.root / "root/bin/mcu_driver.ko").exists())

        # Backup archive privacy and permissions.
        self.assertEqual(rmode(bdir), 0o700)
        self.assertEqual(rmode(bdir / "config-backup.tar"), 0o600)

        # Idempotent second apply still passes status.
        self.run_script("apply", "--yes", "--keep-pubkey", self.owner_pub)
        self.status(check=True)

        # Tamper detection: restoring an Emaldo apt source or vendor binary fails status.
        wfile(self.root, "etc/apt/sources.list.d/emaldo.list", "deb http://files.emaldo.com/mirrors/v2 bullseye main\n")
        t = self.status(check=False)
        self.assertNotEqual(t.returncode, 0)
        self.assertIn("active apt source", t.stdout)
        (self.root / "etc/apt/sources.list.d/emaldo.list").unlink()
        self.status(check=True)
        wfile(self.root, "root/bin/monitor", "vendor again", 0o755)
        self.assertNotEqual(self.status(check=False).returncode, 0)
        # Sanity: original fixture snapshot differs now (expected after apply).
        self.assertNotEqual(before, self.non_backup_files())

    def test_refuses_missing_gates_without_side_effects(self):
        before = self.non_backup_files()
        # No --yes
        r1 = self.run_script("apply", "--keep-pubkey", self.owner_pub, check=False)
        self.assertNotEqual(r1.returncode, 0)
        # Neither key option
        r2 = self.run_script("apply", "--yes", check=False)
        self.assertNotEqual(r2.returncode, 0)
        # Both key options
        r3 = self.run_script(
            "apply", "--yes", "--keep-pubkey", self.owner_pub, "--keep-all-root-keys", check=False
        )
        self.assertNotEqual(r3.returncode, 0)
        self.assertEqual(before, self.non_backup_files(), "preflight gate refusals must not change files")

    def test_uninstalled_key_and_missing_debian_keyring_refused_cleanly(self):
        fresh = self.keys_dir / "fresh.pub"
        key = self.keys_dir / "fresh_key"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)], check=True)
        shutil.move(str(key) + ".pub", fresh)
        before = self.non_backup_files()
        r = self.run_script("apply", "--yes", "--keep-pubkey", fresh, check=False)
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(before, self.non_backup_files(), "no files changed on preflight refusal")

        # Missing Debian keyring refuses before removing Emaldo apt sources.
        (self.root / "usr/share/keyrings/debian-archive-keyring.gpg").unlink()
        r2 = self.run_script(
            "apply", "--yes", "--keep-pubkey", self.owner_pub, check=False
        )
        self.assertNotEqual(r2.returncode, 0)
        self.assertTrue((self.root / "etc/apt/sources.list.d/emaldo.list").exists())
        self.assertTrue((self.root / "root/bin/app").exists())

    def test_keep_all_root_keys_and_keep_vendor_cloud_and_tunnel_options(self):
        # vendor_cloud enabled in JSON (compact with nested braces inside a string).
        wfile(
            self.root,
            "root/emaldo-local/config.json",
            '{"driver":{"vendor_cloud":{"note":"literal } brace","enabled":true},"x":1}}',
        )
        r = self.run_script(
            "apply", "--yes", "--keep-all-root-keys", check=False
        )
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("vendor_cloud", r.stderr)
        self.assertTrue((self.root / "root/bin/app").exists(), "refusal happens before deletion")

        self.run_script(
            "apply", "--yes", "--keep-all-root-keys", "--keep-vendor-cloud", "--keep-access-tunnel", "--skip-apt-update"
        )
        self.status(check=True)
        # All original root keys kept.
        self.assertEqual(len((self.root / "root/.ssh/authorized_keys").read_text().splitlines()), 3)
        hosts = (self.root / "etc/hosts").read_text()
        self.assertIn("0.0.0.0 files.emaldo.com", hosts)
        self.assertNotIn("0.0.0.0 api.emaldo.com", hosts)
        self.assertTrue((self.root / "etc/systemd/system/emaldo-access.service").exists())
        self.assertTrue((self.root / "etc/systemd/system/multi-user.target.wants/emaldo-access.service").is_symlink())
        self.assertFalse((self.root / "etc/systemd/system/monitor.service").exists())
        # Also test --keep-all-root-keys status path.
        self.run_script("status")

    def test_restore_config_only_and_full_archive_roundtrip(self):
        archive = self.make_full_rootfs_tar()
        before = self.non_backup_files()

        bdir = self.apply()
        # Config-only restore brings back small config/scripts/units, not big ELFs.
        self.run_script("restore", "--from", bdir, "--yes")
        self.assertTrue((self.root / "etc/systemd/system/monitor.service").exists())
        self.assertTrue((self.root / "etc/cron.daily/rootfsd-upgrade").is_symlink())
        self.assertEqual(os.readlink(self.root / "etc/cron.daily/rootfsd-upgrade"), "/usr/bin/rootfsd-upgrade")
        self.assertTrue((self.root / "usr/bin/rootfsd-upgrade").exists())
        self.assertTrue((self.root / "root/bin/monitor.disabled").exists())
        self.assertFalse((self.root / "root/bin/app").exists())
        self.assertEqual((self.root / "root/.ssh/authorized_keys").read_text(), before["root/.ssh/authorized_keys"][1].decode())
        self.assertFalse((self.root / "etc/ssh/sshd_config.d/00-lce-takeover.conf").exists())
        # Diag accounts restored to original password hash / shell / sudoers / keys.
        self.assertIn("diag2:!$6$already", (self.root / "etc/shadow").read_text())
        self.assertTrue((self.root / "etc/sudoers.d/diagchan-emaldodiag").exists())

        # Now full-archive restore from a second fresh apply: restore EVERYTHING.
        shutil.rmtree(self.root / "root/emaldo-local/backups")
        bdir2 = self.apply()
        self.run_script("restore", "--from", bdir2, "--yes", "--archive", archive)
        after = self.non_backup_files()
        ld_link = "etc/systemd/system/multi-user.target.wants/lce-driver.service"
        self.assertFalse((self.root / ld_link).is_symlink())
        after[ld_link] = before[ld_link]  # restore deliberately disables LCE boot autostart
        self.assertEqual(set(after.keys()), set(before.keys()), "file/symlink path set differs after full restore")
        diffs = [k for k in before if before[k] != after[k]]
        self.assertEqual(diffs, [], f"files differ after full restore: {diffs[:10]}")
        # No leftover staging directories in /var/tmp.
        self.assertEqual(list((self.root / "var/tmp").iterdir()), [])
        # Backup directory itself is retained for audit.
        self.assertTrue(bdir2.exists())

    def test_restrictive_resolv_conf_mode_fixed_and_restorable(self):
        wfile(self.root, "etc/resolv.conf", "nameserver 192.168.50.1\n", 0o600)
        bdir = self.apply()
        self.assertEqual(rmode(self.root / "etc/resolv.conf"), 0o644)
        self.assertEqual((self.root / "etc/resolv.conf").read_text(), "nameserver 192.168.50.1\n")
        self.status(check=True)
        # Restore brings back original mode 0600 and contents from config tar.
        self.run_script("restore", "--from", bdir, "--yes")
        self.assertEqual(rmode(self.root / "etc/resolv.conf"), 0o600)

    def test_stale_loopback_resolver_repair(self):
        # Case 1: dead 127.0.0.1 pin + valid backup -> repaired offline, left writable.
        wfile(self.root, "etc/resolv.conf", "nameserver 127.0.0.1\n")
        wfile(self.root, "root/emaldo-local/state/resolv.conf.bak", "nameserver 192.168.50.1\n")
        self.apply()
        self.assertIn("192.168.50.1", (self.root / "etc/resolv.conf").read_text())
        self.assertNotIn("nameserver 127.0.0.1", (self.root / "etc/resolv.conf").read_text())

        # Case 2: normal resolver + different backup -> untouched.
        for p in (self.root / "root/emaldo-local/backups").glob("vendor-lockout-*"):
            shutil.rmtree(p)
        wfile(self.root, "etc/resolv.conf", "nameserver 192.0.2.53\n")
        self.apply()
        self.assertEqual((self.root / "etc/resolv.conf").read_text(), "nameserver 192.0.2.53\n")

    def test_simulated_immutable_files_and_directories(self):
        archive = self.make_full_rootfs_tar()
        # Fake lsattr/chattr/rm backed by a JSON flag set, so rm refuses to unlink
        # inside an immutable directory just like ext4.
        state_file = self.tmp / "immutable.json"
        immutable_paths = [
            str(self.root / "etc/hosts"),
            str(self.root / "etc/apt/sources.list"),
            str(self.root / "etc/rc.local"),
            str(self.root / "root/bin"),  # immutable DIRECTORY
            str(self.root / "etc/systemd/system/monitor.service"),
        ]
        state_file.write_text(json.dumps({p: True for p in immutable_paths}))
        fakebin = self.tmp / "fakebin"
        fakebin.mkdir()

        lsattr_py = fakebin / "lsattr"
        lsattr_py.write_text(
            "#!/usr/bin/env python3\n"
            "import json,sys,os\n"
            "st=json.load(open(os.environ['IMM_STATE']))\n"
            "p=sys.argv[-1]\n"
            "print(('----i      ' if st.get(p) else '----------- ') + p)\n"
        )
        chattr_py = fakebin / "chattr"
        chattr_py.write_text(
            "#!/usr/bin/env python3\n"
            "import json,sys,os\n"
            "f=os.environ['IMM_STATE']\n"
            "st=json.load(open(f))\n"
            "flag,paths=sys.argv[1],sys.argv[2:]\n"
            "with open(os.environ['IMM_CALLS'],'a') as log:\n"
            "    for p in paths: log.write(flag+' '+p+'\\n')\n"
            "for p in paths: st[p] = (flag == '+i')\n"
            "json.dump(st, open(f,'w'))\n"
        )
        rm_py = fakebin / "rm"
        rm_py.write_text(
            "#!/usr/bin/env python3\n"
            "import json,sys,os\n"
            "st=json.load(open(os.environ['IMM_STATE']))\n"
            "paths=[a for a in sys.argv[1:] if not a.startswith('-')]\n"
            "for p in paths:\n"
            "    ap=os.path.abspath(p)\n"
            "    if st.get(ap) or st.get(os.path.dirname(ap)):\n"
            "        sys.stderr.write('rm: cannot remove %s: Operation not permitted\\n' % ap)\n"
            "        sys.exit(1)\n"
            "os.execv('/bin/rm', ['/bin/rm'] + sys.argv[1:])\n"
        )
        for s in [lsattr_py, chattr_py, rm_py]:
            s.chmod(0o755)
        calls_file = self.tmp / "chattr-calls.log"
        calls_file.write_text("")
        env = {
            "PATH": f"{fakebin}:{os.environ['PATH']}",
            "IMM_STATE": state_file,
            "IMM_CALLS": calls_file,
        }
        self.run_script("apply", "--yes", "--keep-pubkey", self.owner_pub, env=env)
        self.assertFalse((self.root / "root/bin/app").exists())
        self.assertFalse((self.root / "etc/systemd/system/monitor.service").exists())
        self.assertTrue((self.root / "etc/rc.local").exists())
        calls = calls_file.read_text()
        self.assertIn(f"-i {self.root}/root/bin", calls, "parent dir immutable flag cleared before rm")
        self.assertIn(f"+i {self.root}/root/bin", calls, "original dir immutable flag restored after apply")

        # Restore from a pre-lockout full archive restores deleted binaries and configs.
        bdir2 = self.latest_backup()
        self.run_script("restore", "--from", bdir2, "--yes", "--archive", archive, env=env)
        self.assertTrue((self.root / "root/bin/app").exists())
        self.assertIn("insmod /root/bin/mcu_driver.ko", (self.root / "etc/rc.local").read_text())

        # Partial archive (made while vendor app is deleted) refused before live changes.
        self.apply()
        partial_archive = self.tmp / "partial.tar"
        subprocess.run(["tar", "-cf", str(partial_archive), "-C", str(self.root), "."], check=True)
        snapshot_before = self.non_backup_files()
        r_part = self.run_script("restore", "--from", bdir2, "--yes", "--archive", partial_archive, check=False)
        self.assertNotEqual(r_part.returncode, 0)
        self.assertIn("does not contain all", r_part.stderr)
        self.assertEqual(snapshot_before, self.non_backup_files())

    def test_mcu_module_drift_warning_and_installed_package_list(self):
        fakebin = self.tmp / "fakebin-mod"
        fakebin.mkdir()
        modinfo = fakebin / "modinfo"
        modinfo.write_text(
            "#!/bin/sh\n"
            'if [ "$2" = "version" ]; then echo 1.0.5; else echo DISKSRC; fi\n'
        )
        modinfo.chmod(0o755)
        self.apply()
        res = self.status(check=True, env={"PATH": f"{fakebin}:{os.environ['PATH']}"})
        # status writes mcu INFO/WARNING on stderr via mcu_mod_status
        combined = res.stdout + res.stderr
        self.assertIn("1.0.4", combined)
        self.assertIn("1.0.5", combined)
        self.assertIn("DISK", combined)

        # Pure shell helper parses only installed iot-v2 packages.
        out = subprocess.run(
            [
                "sh",
                "-c",
                'VENDOR_LOCKOUT_LIB_ONLY=1 . "$1"; ROOT="$2"; installed_iot_packages',
                "sh",
                str(SCRIPT),
                str(self.root),
            ],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.splitlines()
        self.assertEqual(sorted(out), ["iot-v2-mcu:armhf", "iot-v2-release"])



    def test_restore_accepts_archive_members_without_dot_slash_prefix(self):
        import tarfile
        before = self.non_backup_files()
        vendor_rel = ["root/bin/app", "root/bin/monitor", "root/bin/monitor-dog", "root/bin/ota"]
        # Build a tar containing ONLY the deleted executables, arcnames like
        # NAS device-rootfs.tar ("root/bin/app", no leading ./ or /).
        archive = self.tmp / "nas-members-only.tar"
        with tarfile.open(archive, "w") as tf:
            for rel in vendor_rel:
                kind, data, mode = before[rel]
                self.assertEqual(kind, "file")
                info = tarfile.TarInfo(rel)
                info.size = len(data)
                info.mode = mode
                import io
                tf.addfile(info, io.BytesIO(data))
        bdir = self.apply()
        for rel in vendor_rel:
            self.assertFalse((self.root / rel).exists())
        self.run_script("restore", "--from", bdir, "--yes", "--archive", archive)
        for rel in vendor_rel:
            self.assertEqual((self.root / rel).read_bytes(), before[rel][1])
            self.assertEqual(rmode(self.root / rel), before[rel][2])

    def test_real_process_functions_with_fake_proc_and_set_e(self):
        # Uses real apt_dpkg_busy, stop_running_rootfsd and kill_vendor_binary_processes
        # (NOT stubbed), with fake PROC_ROOT and shell kill() shadowed to only log.
        fakeproc = self.tmp / "fakeproc"
        def proc_entry(pid: int, comm: str, cmdline: str | None = None, exe: str | None = None):
            d = fakeproc / str(pid)
            d.mkdir(parents=True, exist_ok=True)
            (d / "comm").write_text(comm + "\n")
            if cmdline is not None:
                (d / "cmdline").write_bytes(cmdline.encode().replace(b" ", b"\x00") + b"\x00")
            if exe is not None:
                (d / "exe").symlink_to(exe)

        # Logger-like and sshd processes must never be matched or signalled.
        proc_entry(501, "tail", "tail -F /root/emaldo-local/driver-stderr.log", "/usr/bin/tail")
        proc_entry(502, "grep", "grep --line-buffered dbg", "/usr/bin/grep")
        proc_entry(503, "sshd", "sshd: root@pts/0", "/usr/sbin/sshd")
        # Vendor rootfsd bash script + monitor binary processes should be targeted.
        proc_entry(601, "bash", "/bin/bash /usr/bin/rootfsd-upgrade", "/usr/bin/bash")
        proc_entry(602, "monitor", "/root/bin/monitor", "/root/bin/monitor")
        # dpkg busy test uses a separate comm entry added later.

        body = (
            f'export PROC_ROOT="{fakeproc}"\n'
            f'ROOT="{self.root}"; OFFLINE=0\n'
            f'TMP_WORK="{self.tmp / "pw-tmp"}"; mkdir -p "$TMP_WORK"\n'
            # Source library before overriding kill? Source first then override below.
        )
        harness = (
            'set -eu\n'
            'VENDOR_LOCKOUT_LIB_ONLY=1\n'
            'VENDOR_LOCKOUT_LIB_ONLY=1\n'
            f'PROC_ROOT="{fakeproc}" . "{SCRIPT}"\n'
            f'PROC_ROOT="{fakeproc}"\n'
            f'ROOT="{self.root}"\n'
            'OFFLINE=0\n'
            f'TMP_WORK="{self.tmp / "pw-tmp"}"; mkdir -p "$TMP_WORK"\n'
            'kill() { echo "stub-kill $*" >> "$ONLINE_LOG"; return 0; }\n'
            'apt_dpkg_busy && { echo "unexpected busy" >&2; exit 9; } || true\n'
            'stop_running_rootfsd\n'
            'kill_vendor_binary_processes\n'
            'echo "REAL-PROCESS-FUNCTIONS-OK"\n'
        )
        log = self.tmp / "proc-kill-calls.log"
        log.write_text("")
        env = os.environ.copy()
        fakebin = self.tmp / "proc-bin"
        fakebin.mkdir(exist_ok=True)
        (fakebin / "pkill").write_text("#!/bin/sh\nexit 0\n")
        (fakebin / "pkill").chmod(0o755)
        env["PATH"] = f"{fakebin}:{env['PATH']}"
        env["ONLINE_LOG"] = str(log)
        env["PROC_ROOT"] = str(fakeproc)
        r = subprocess.run(["sh", "-s"], input=harness, text=True, capture_output=True, env=env, timeout=30)
        self.assertEqual(r.returncode, 0, f"stdout={r.stdout}\nstderr={r.stderr}")
        self.assertIn("REAL-PROCESS-FUNCTIONS-OK", r.stdout)
        kills = log.read_text()
        self.assertIn("stub-kill -STOP 601", kills)
        self.assertIn("stub-kill -KILL 601", kills)
        self.assertIn("stub-kill -TERM 602", kills)
        self.assertIn("stub-kill -KILL 602", kills)
        # Never signal logger or sshd PIDs.
        for safe_pid in ["501", "502", "503"]:
            self.assertNotIn(f" {safe_pid}", kills, f"signalled safe process {safe_pid}: {kills}")

        # Busy dpkg detected (tested separately so no 60 s wait).
        proc_entry(604, "dpkg", "dpkg --configure -a", "/usr/bin/dpkg")
        harness2 = (
            'set -eu\n'
            'VENDOR_LOCKOUT_LIB_ONLY=1\n'
            'VENDOR_LOCKOUT_LIB_ONLY=1\n'
            f'PROC_ROOT="{fakeproc}"\n'
            f'. "{SCRIPT}"\n'
            f'PROC_ROOT="{fakeproc}"\n'
            'apt_dpkg_busy && echo DPKG-BUSY-DETECTED\n'
        )
        r2 = subprocess.run(["sh", "-s"], input=harness2, text=True, capture_output=True, env=env, timeout=30)
        self.assertEqual(r2.returncode, 0, r2.stderr)
        self.assertIn("DPKG-BUSY-DETECTED", r2.stdout)

    def _online_harness(self, body: str, pre_hold: str = "iot-v2-release\n"):
        # Run body with ROOT=fake root and OFFLINE=0 and all OS tools stubbed.
        fakebin = self.tmp / "online-bin"
        fakebin.mkdir(exist_ok=True)
        log = self.tmp / "online-calls.log"
        log.write_text("")
        state = self.tmp / "online-state.json"
        state.write_text(json.dumps({
            "active": ["lce-driver.service", "ssh.service", "net-helper.service"],
            "holds": [x for x in pre_hold.splitlines() if x],
        }))

        def exe(name: str, text: str) -> None:
            p = fakebin / name
            p.write_text("#!/usr/bin/env python3\n" + text)
            p.chmod(0o755)

        common = (
            "import sys,json,os\n"
            "st_p=os.environ['ONLINE_STATE']\n"
            "log_p=os.environ['ONLINE_LOG']\n"
            "st=json.load(open(st_p))\n"
            "args=sys.argv[1:]\n"
            "open(log_p,'a').write(os.path.basename(sys.argv[0])+' '+' '.join(args)+'\\n')\n"
            "def save(): json.dump(st, open(st_p,'w'))\n"
        )

        exe("systemctl", common + r'''
cmd = args[0] if args else ''
rest = args[1:]
if cmd == 'is-active':
    unit = rest[-1]
    sys.exit(0 if unit in st['active'] else 3)
if cmd in ('stop', 'disable', 'enable', 'reload', 'start'):
    for u in rest:
        if u.startswith('-'): continue
        if cmd in ('stop', 'disable'):
            st['active'] = [x for x in st['active'] if x != u]
        elif cmd in ('enable', 'start') and u not in st['active']:
            st['active'].append(u)
    save()
sys.exit(0)
''')
        exe("apt-mark", common + r'''
cmd = args[0] if args else ''
if cmd == 'showhold':
    print('\n'.join(st['holds']))
elif cmd == 'hold':
    for p in args[1:]:
        if p not in st['holds']: st['holds'].append(p)
    save()
elif cmd == 'unhold':
    st['holds'] = [h for h in st['holds'] if h not in args[1:]]
    save()
sys.exit(0)
''')
        exe("apt-get", common + r'''
if 'update' in args and os.environ.get('APT_UPDATE_FAIL') == '1':
    sys.exit(100)
if 'update' in args and os.environ.get('APT_UPDATE_SOFT_FAIL') == '1':
    print("Err:1 http://deb.debian.org/debian bullseye InRelease")
    print("  Temporary failure resolving 'deb.debian.org'")
    sys.exit(0)
sys.exit(0)
''')
        exe("sshd", common + r'''
root = os.environ['FAKE_ROOT']
dropin = os.path.join(root, 'etc/ssh/sshd_config.d/00-lce-takeover.conf')
if args and args[0] == '-t':
    if os.environ.get('SSHD_FAIL_ON_DROPIN') == '1' and os.path.exists(dropin):
        sys.exit(1)
    sys.exit(0)
if args and args[0] == '-T':
    print('passwordauthentication no')
    print('pubkeyauthentication yes')
    print('permitrootlogin without-password')
sys.exit(0)
''')
        exe("pkill", common + "sys.exit(0)\n")
        exe("ip", common + "sys.exit(0)\n")
        exe("ss", common + "sys.exit(0)\n")
        exe("timeout", common + "import os; os.execvp(sys.argv[1], sys.argv[1:])\n")
        exe("id", "import sys,os; print('0' if sys.argv[1:]==['-u'] else os.getuid())\n")

        harness = (
            'VENDOR_LOCKOUT_LIB_ONLY=1\n'
            'set -eu\n'
            f'. "{SCRIPT}"\n'
            f'ROOT="{self.root}"\n'
            'OFFLINE=0\n'
            f'PROC_ROOT="{self.tmp / "fakeproc"}"\n'
            '( mkdir -p "$PROC_ROOT" )\n'
            # Override shell kill builtin so tests can never signal real processes.
            'kill() { echo "stub-kill $*" >> "$ONLINE_LOG"; return 0; }\n'
            + body
            + "\n"
        )
        env = os.environ.copy()
        env.update({
            "PATH": f"{fakebin}:{env['PATH']}",
            "ONLINE_STATE": str(state),
            "ONLINE_LOG": str(log),
            "FAKE_ROOT": str(self.root),
        })
        env["PROC_ROOT"] = str(self.tmp / "fakeproc")
        res = subprocess.run(["sh", "-s"], input=harness, capture_output=True, text=True, env=env, timeout=90)
        calls = log.read_text()
        st = json.loads(state.read_text())
        return res, calls, st

    def test_online_apt_soft_failure_warns_despite_exit_zero(self):
        base_vars = (
            f'ASSUME_YES=1; KEEP_PUBKEYS="{self.owner_pub}"; KEEP_ALL_ROOT_KEYS=0; '
            'KEEP_VENDOR_CLOUD=1; KEEP_ACCESS_TUNNEL=0; '
        )
        body_soft = base_vars + (
            'export APT_UPDATE_SOFT_FAIL=1 SKIP_APT_UPDATE=0 APT_UPDATE_FAIL=0\n'
            'do_apply\n'
        )
        res_soft, _, _ = self._online_harness(body_soft)
        self.assertEqual(res_soft.returncode, 0, res_soft.stderr)
        self.assertIn("WARNING: apt-get update did not fetch", res_soft.stderr)

    def test_online_flow_hold_order_sshd_rollback_and_driver_gate(self):
        base_vars = (
            f'ASSUME_YES=1; KEEP_PUBKEYS="{self.owner_pub}"; KEEP_ALL_ROOT_KEYS=0; '
            'KEEP_VENDOR_CLOUD=0; KEEP_ACCESS_TUNNEL=0; SKIP_APT_UPDATE=1; '
        )
        body_inactive = base_vars + (
            'python3 -c "import json,os; p=os.environ[\'ONLINE_STATE\']; s=json.load(open(p)); '
            's[\'active\'].remove(\'lce-driver.service\'); json.dump(s, open(p,\'w\'))"\n'
            'do_apply\n'
        )
        res, calls, st = self._online_harness(body_inactive)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("lce-driver.service must be active", res.stderr)
        self.assertTrue((self.root / "root/bin/app").exists())
        self.assertFalse("systemctl stop monitor-dog.service" in calls)

        sshd_before = (self.root / "etc/ssh/sshd_config").read_bytes()
        keys_before = (self.root / "root/.ssh/authorized_keys").read_bytes()
        body_sshd_fail = base_vars + (
            'export SSHD_FAIL_ON_DROPIN=1\n'
            'do_apply\n'
        )
        res2, calls2, st2 = self._online_harness(body_sshd_fail)
        self.assertNotEqual(res2.returncode, 0)
        self.assertIn("sshd validation failed", res2.stderr)
        self.assertEqual((self.root / "etc/ssh/sshd_config").read_bytes(), sshd_before)
        self.assertEqual((self.root / "root/.ssh/authorized_keys").read_bytes(), keys_before)
        self.assertFalse((self.root / "etc/ssh/sshd_config.d/00-lce-takeover.conf").exists())
        self.assertTrue((self.root / "root/bin/app").exists())
        self.assertTrue((self.root / "etc/apt/sources.list.d/emaldo.list").exists())

        pre_hold = "iot-v2-release\n"
        body_ok = base_vars + (
            'export APT_UPDATE_FAIL=1 SKIP_APT_UPDATE=0\n'
            'do_apply\n'
            'echo "---STATUS-CHECK---"\n'
            'check_status\n'
        )
        res3, calls3, st3 = self._online_harness(body_ok, pre_hold=pre_hold)
        self.assertEqual(res3.returncode, 0, f"stdout={res3.stdout}\nstderr={res3.stderr}")
        self.assertIn("lockout checks PASSED", res3.stdout)
        self.assertIn("WARNING: apt-get update did not fetch", res3.stderr)
        self.assertLess(calls3.index("systemctl stop monitor-dog.service"), calls3.index("systemctl stop monitor.service"))
        self.assertIn("systemctl daemon-reload", calls3)
        self.assertIn("systemctl reload ssh.service", calls3)
        self.assertIn("systemctl reload net-helper.service", calls3)
        self.assertIn("pkill -x pppd", calls3)
        self.assertEqual(sorted(st3["holds"]), ["iot-v2-mcu:armhf", "iot-v2-release"])

        bdir = sorted((self.root / "root/emaldo-local/backups").glob("vendor-lockout-*"))[-1]
        res_ref, _, _ = self._online_harness(
            f'RESTORE_FROM="{bdir}"; RESTORE_ARCHIVE=""; ASSUME_YES=1; do_restore\n',
            pre_hold="\n".join(st3["holds"]) + "\n",
        )
        self.assertNotEqual(res_ref.returncode, 0)
        self.assertIn("lce-driver.service is still active", res_ref.stderr)

        res4, calls4, st4 = self._online_harness(
            'systemctl stop lce-driver.service; systemctl disable lce-driver.service\n'
            f'RESTORE_FROM="{bdir}"; RESTORE_ARCHIVE=""; ASSUME_YES=1; do_restore\n',
            pre_hold="\n".join(st3["holds"]) + "\n",
        )
        self.assertEqual(res4.returncode, 0, res4.stderr)
        self.assertEqual(sorted(st4["holds"]), ["iot-v2-release"])
        self.assertTrue((self.root / "etc/apt/sources.list.d/emaldo.list").exists())


    def test_sshd_include_moved_above_match_block(self):
        wfile(
            self.root,
            "etc/ssh/sshd_config",
            "Port 59282\nInclude /etc/ssh/sshd_config.d/*.conf\nPermitRootLogin yes\nMatch User root\n    PasswordAuthentication yes\n",
            0o600,
        )
        self.apply()
        lines = (self.root / "etc/ssh/sshd_config").read_text().splitlines()
        self.assertEqual(lines[0], "Include /etc/ssh/sshd_config.d/*.conf")
        self.assertEqual(sum(1 for l in lines if l.startswith("Include ")), 1)
        self.assertLess(lines.index("Include /etc/ssh/sshd_config.d/*.conf"), lines.index("Match User root"))
        self.status(check=True)


    def test_packaging_and_uninstall_safety_guards(self):
        rel_yml = (REPO / ".github/workflows/release.yml").read_text()
        self.assertIn("app/deploy/vendor-lockout.sh", rel_yml)
        deploy_sh = (REPO / "app/deploy/deploy.sh").read_text()
        self.assertIn("deploy/vendor-lockout.sh", deploy_sh)
        install_sh = (REPO / "app/deploy/install.sh").read_text()
        self.assertIn("vendor-lockout.sh", install_sh)
        # Destructive lockout must NEVER be run automatically by install.sh.
        self.assertNotIn("vendor-lockout.sh apply", install_sh)
        uninstall_sh = (REPO / "app/deploy/uninstall.sh").read_text()
        guard_pos = uninstall_sh.index("refusing uninstall: vendor lockout is active")
        self.assertLess(guard_pos, uninstall_sh.index('"$BIN" --config "$CONF" mode vendor'))
        self.assertLess(guard_pos, uninstall_sh.index('rm -rf /root/emaldo-local'))
        self.assertTrue(SCRIPT.stat().st_mode & 0o111, "vendor-lockout.sh must be executable in git")


if __name__ == "__main__":
    unittest.main()
