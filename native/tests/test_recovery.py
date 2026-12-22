"""Offline boot tests: rewrite all camera paths, mock side effects in ash/sh."""

import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


NATIVE = Path(__file__).resolve().parents[1]
CARD = """RTSP_USER=new
RTSP_PASSWORD=rtsp-secret
HTTP_USER=api
HTTP_PASSWORD=api-secret
SSID=new-network
PSK=passphrase
"""
STUBS = r'''
sync() { :; }
reboot() { echo reboot >> "$TRACE"; }
mount() { exit 90; }
dd() {
    if [ "${SLOW_READ:-}" = 1 ]; then sleep 2; fi
    command dd "$@"
}
mv() {
    if [ "$2" = "${FAIL_MOVE:-}" ]; then return 1; fi
    command mv "$@" || return 1
    if [ "$2" = "${CUT_AFTER:-}" ]; then exit 99; fi
    return 0
}
rm() {
    if [ "$2" = "${FAIL_REMOVE:-}" ]; then return 1; fi
    command rm "$@"
}
'''


class Recovery(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.nv = self.root / 'home/nvram/system'
        self.profile = self.nv.parent / 'fs_config/wpa_supplicant.conf'
        self.scripts = self.root / 'home/script'
        self.card = self.root / 'tmp/sd'
        self.trace = self.root / 'trace'
        self.auth = self.nv / 'standalone_auth.conf'
        self.journal = self.nv / '.c220-provision'
        self.pending = self.nv / '.c220-provision-pending'
        self.reset = self.nv / '.c220-reset-pending'
        self.rescue = self.root / 'tmp/c220-rescue-wpa_supplicant.conf'
        for directory in (self.nv, self.profile.parent, self.scripts, self.card,
                          self.root / 'proc', self.root / 'usr/sbin'):
            directory.mkdir(parents=True)
        (self.root / 'proc/mounts').write_text(
            f'fake {self.nv.parent} jffs2 rw,test\nfake {self.card} vfat ro,test\n')
        telnet = self.root / 'usr/sbin/telnetd'
        telnet.write_text('#!/bin/sh\necho shell >> "$TRACE"\n')
        telnet.chmod(0o700)
        self.trace.touch()
        for name in ('recovery', 'rescue', 'factory-reset', 'startup', 'wifi'):
            file = f'c220-{name}.sh'
            script = (NATIVE / file).read_text()
            script = re.sub(r'/(?:home|tmp|var|proc|usr|sys|oem|dev/mmcblk)\b|/dev/mmcblk',
                            lambda m: str(self.root) + m[0], script)
            if name == 'startup':
                # Exercise only the state gate, never process handling.
                script = script.split('# The network and the button')[0] + '\nexit 0\n'
            if name == 'wifi':
                script = script.split('wait_for_interface()')[0] + '''
wait_for_interface() { return 0; }
wlan0_has_address() { return 0; }
supplicant_running() { return 0; }
rescue_connected() { return 0; }
connect() { echo connect >> "$TRACE"; }
ifconfig() { :; }
sleep() { exit 98; }
''' + 'trim_log\nlog_message "Wi-Fi bootstrap started"' + script.split(
                    'trim_log\nlog_message "Wi-Fi bootstrap started"')[1]
                script = script.replace('active_profile=$PROFILE', 'active_profile=$RESCUE_BOOT_PROFILE')
                script = script.replace('rescue_shell_started=1',
                                        'rescue_shell_started=1; wait; rm -f "$RESCUE_BOOT_PROFILE"')
            dest = self.scripts / file
            dest.write_text('#!/bin/sh\n' + STUBS + script)
            dest.chmod(0o700)
        self.profile.write_text('owner')
        self.auth.write_text('old-auth')
        (self.nv / 'standalone_rtsp_password').write_text('old-secret')
        (self.card / 'provision.txt').write_text(CARD)

    def boot(self, name='recovery', status=0, **env):
        result = subprocess.run([os.getenv('TEST_SH', '/bin/sh'), self.scripts / f'c220-{name}.sh'],
                                env=dict(PATH=os.environ['PATH'], TRACE=self.trace, **env),
                                timeout=5, capture_output=True, text=True)
        self.assertEqual(result.returncode, status, result.stderr)

    def state(self):
        return {f: (f.read_bytes(), f.stat().st_mode) for f in self.nv.parent.rglob('*') if f.is_file()}

    def test_success_and_wifi_precedence(self):
        (self.card / 'wifi.txt').write_text('SSID=override\nMODE=NONE\n')
        self.boot()
        self.assertIn('ssid="override"', self.profile.read_text())
        self.assertIn('STANDALONE_RTSP_USERNAME=new', self.auth.read_text())
        self.assertEqual((self.nv / 'standalone_http_password').read_text(), 'api-secret\n')
        self.assertEqual(self.auth.stat().st_mode & 0o777, 0o600)
        self.assertFalse(self.journal.exists() or self.pending.exists())

    def test_reject_whole_card(self):
        old = self.state()
        for name, content in [('wifi.txt', 'SSID=bad\nPSK=short'), ('cert.pem', 'unpaired'),
                              ('provision.txt', CARD.replace('passphrase', 'bad')),
                              ('provision.txt', CARD + 'X' * 8192), ('provision.txt', CARD + '\0')]:
            with self.subTest(name=name, size=len(content)):
                (self.card / name).write_text(content)
                self.boot()
                self.assertEqual(self.state(), old)
                (self.card / name).unlink()
                (self.card / 'provision.txt').write_text(CARD)

    def test_read_deadline_ignores_entire_card_including_maintenance(self):
        old = self.state()
        (self.card / 'maintenance.txt').touch()
        self.boot(SLOW_READ='1', CARD_READ_TIMEOUT_SECONDS='0')
        self.assertEqual(self.state(), old)
        self.assertEqual(self.trace.read_text(), '')
        self.assertIn('card read did not finish', (self.root / 'tmp/c220-recovery.log').read_text())

    def test_certificate_staging_and_bounds(self):
        old = self.state()
        cert = self.card / 'cert.pem'
        key = self.card / 'key.pem'
        cert.write_text('-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----\n')
        for bad in ('', 'not PEM', 'x' * 16385):
            key.write_text(bad)
            self.boot()
            self.assertEqual(self.state(), old)
        # A well-framed mismatch must still fail the firmware preflight.
        checker = self.root / 'home/c220-firmware'
        checker.write_text("""#!/bin/sh
[ "$1" = --check-tls ] && [ "$#" = 3 ] &&
[ -s "$2" ] && [ -s "$3" ] && [ "$TLS_VALID" = 1 ]
""")
        checker.chmod(0o700)
        key.write_text('-----BEGIN PRIVATE KEY-----\nYWJj\n-----END PRIVATE KEY-----\n')
        self.boot()
        self.assertEqual(self.state(), old)
        self.boot(TLS_VALID='1', FAIL_MOVE=self.journal / self.profile.name)
        self.assertEqual(self.state(), old)
        self.boot(TLS_VALID='1')
        for source, mode in [(cert, 0o644), (key, 0o600)]:
            dest = self.nv / ('standalone_rtsp_' + source.name)
            self.assertEqual(dest.read_bytes(), source.read_bytes())
            self.assertEqual(dest.stat().st_mode & 0o777, mode)

    def test_rollback_on_rename_failure(self):
        old = self.state()
        self.boot(FAIL_MOVE=self.journal / self.auth.name)
        self.assertEqual(self.state(), old)

    def test_power_cut_during_commit_and_again_during_undo(self):
        old = self.state()
        self.boot(status=99, CUT_AFTER=self.journal / self.profile.name)
        self.assertTrue(self.pending.exists())
        self.boot('startup', status=1)
        self.boot(status=99, CUT_AFTER=self.journal / 'standalone_rtsp_password.old')
        self.boot()
        self.assertEqual(self.state(), old)
        self.assertEqual(self.trace.read_text(), '')

    def test_reset_wins_over_pending_rollback(self):
        self.boot(status=99, CUT_AFTER=self.journal / self.profile.name)
        (self.card / 'maintenance.txt').touch()
        self.boot('factory-reset', status=1, FAIL_REMOVE=self.profile)
        self.assertTrue(self.reset.exists())
        self.boot(status=1, FAIL_REMOVE=self.profile)
        self.boot('startup', status=1)
        self.boot()
        self.assertEqual(self.state(), {})
        self.assertIn('id_str="c220-rescue"', self.rescue.read_text())
        self.assertEqual(self.trace.read_text(), '')

    def test_normal_reset_replays_once_without_reboot_loop(self):
        self.boot('factory-reset', DRY_RUN='1')
        self.assertTrue(self.auth.exists() and self.profile.exists())
        self.assertFalse(self.reset.exists())
        self.boot('factory-reset')
        self.assertTrue(self.reset.exists())
        self.boot()
        self.assertEqual(self.trace.read_text(), 'reboot\n')
        self.assertEqual(self.state(), {})
        self.boot()
        self.assertIn('STANDALONE_RTSP_USERNAME=new', self.auth.read_text())

    def test_missing_auth_does_not_open_owner_shell(self):
        self.auth.unlink()
        (self.card / 'provision.txt').unlink()
        self.boot()
        self.assertFalse(self.rescue.exists())
        self.assertEqual(self.trace.read_text(), '')

    def test_no_owner_fallback_after_rescue_shell(self):
        self.rescue.write_text('rescue')
        self.boot('wifi', status=1)
        self.assertEqual(self.trace.read_text(), 'shell\n')


if __name__ == '__main__':
    unittest.main()
