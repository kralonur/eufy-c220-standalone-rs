"""Offline simulations. No credentials, camera connections or external processes."""

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, call, patch


spec = importlib.util.spec_from_file_location("home_update", Path(__file__).parents[1] / "c220-home-update.py")
up = importlib.util.module_from_spec(spec)
spec.loader.exec_module(up)
OLD = "aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa"
NEW = "bbbbbbbb-bbbb-4bbb-bbbb-bbbbbbbbbbbb"
BOOT = "cat /proc/sys/kernel/random/boot_id"
PIN = "ab" * 32


class UpdateTests(unittest.TestCase):
    def setUp(self):
        self.connect = self.patch(up.socket, "create_connection", side_effect=AssertionError("network"))
        self.run = self.patch(up.subprocess, "run", side_effect=AssertionError("process"))
        self.patch(up.time, "sleep")
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        w = self.work = object.__new__(up.Work)
        w.root = Path(root.name)
        w.camera = "camera.invalid"
        w.config = {"cert_sha256": PIN}
        self.patch(up, "HOME_BYTES", new=3)
        self.patch(up, "NVRAM_BYTES", new=2)
        w.path("mtd6-home-before.bin").write_bytes(b"old")
        w.path("mtd7-nvram-before.private.bin").write_bytes(b"nv")
        w.path("mtd6-home-after.bin").write_bytes(b"new")
        up.write_json(w.path("backup.json"), {"boot": OLD, "remote": w.remote,
                      "home_sha256": up.sha256(b"old"), "nvram_sha256": up.sha256(b"nv")})
        up.write_json(w.path("flash-verified.json"), {
            "byte_equal": True, "tail_preserved": True, "owner_protected_preserved": True,
            "home_sha256": up.sha256(b"new"), "home_md5": up.md5(b"new")})
        self.old = Mock()
        self.old.run.side_effect = {BOOT: OLD, "cat /proc/uptime": "500.1 300.2",
            "md5sum /dev/mtd6": up.md5(b"new"), f"mkdir {w.remote}/reboot.lock": "",
            f"cat {w.remote}/state": "READBACK_VERIFIED_DO_NOT_REBOOT_YET"}.__getitem__
        self.new = Mock()
        self.new.run.side_effect = {BOOT: NEW, "md5sum /dev/mtd6": up.md5(b"new")}.__getitem__
        w.shell = Mock(side_effect=[self.old, self.new])
        w.request = Mock(side_effect=['{"ready":true}', '{"stream":{"uptime_sec":1}}', '{}'])
        self.ports = self.patch(up, "port_open", return_value=False)

    def patch(self, obj, name, **kwargs):
        p = patch.object(obj, name, **kwargs)
        self.addCleanup(p.stop)
        return p.start()

    def test_shell_waits_for_ack_then_peer_eof(self):
        q = object.__new__(up.Shell)
        q.socket = Mock()
        self.patch(up.time, "time_ns", return_value=1)
        q.socket.recv.side_effect = [b"C220_BEGIN10\r\nC220_STATUS10:0:END\r\n", b"# ", b""]
        q.reboot_once()
        self.assertEqual(q.socket.recv.call_count, 3)
        q.socket.sendall.assert_called_once()
        self.assertIn(b"sync && reboot", q.socket.sendall.call_args.args[0])
        q.socket.recv.side_effect = [b""]
        with self.assertRaisesRegex(up.StepFailed, "disconnected"):
            q.reboot_once()
        self.assertEqual(q.socket.sendall.call_count, 2)

    def test_reboot_hands_off_only_to_verify_and_cleans_up_on_failure(self):
        w = self.work
        up.step_reboot(w)
        self.old.reboot_once.assert_called_once()
        self.old.close.assert_called_once()
        self.assertEqual(w.path("new-boot.txt").read_text().strip(), NEW)
        self.assertTrue(w.json("reboot-acknowledged.json")["session_closed"])
        self.new.socket.sendall.assert_not_called()
        w.shell.side_effect = [self.new]
        up.write_json(w.path("deployment.json"), {})
        self.new.read_binary.return_value = b"bad"
        with self.assertRaisesRegex(up.StepFailed, "flash after"):
            up.step_verify(w, None, None)
        self.new.socket.sendall.assert_called_once_with(b"killall telnetd\n")
        self.assertEqual(self.ports.call_args_list, [call(w.camera, 23)] * 2)

    def test_verify_never_kills_the_wrong_boot_listener(self):
        w = self.work
        up.issue_once(w, "reboot-issued.json", OLD)
        w.path("new-boot.txt").write_text(NEW)
        with self.assertRaisesRegex(up.StepFailed, "unexpected boot"):
            up.step_verify(w, None, None)
        self.old.close.assert_called_once()
        self.old.socket.sendall.assert_not_called()
        self.ports.assert_not_called()

    def test_successful_verify_closes_shell_before_final_port_map(self):
        w = self.work
        up.issue_once(w, "reboot-issued.json", OLD)
        w.path("new-boot.txt").write_text(NEW)
        w.rtsps_port = 322
        up.write_json(w.path("deployment.json"), {"firmware_md5": "fw", "engine_md5": "engine"})
        for name in ("owner-before-checks.md5", "protected.before.md5"):
            w.path(name).write_text("same  /example\n")
        self.new.read_binary.return_value = b"new"
        self.new.run.side_effect = [NEW, "fw", "engine", "same", "same", "0", "0", "1",
                                    "starting PTZ homing sweep\nPTZ centred"]
        w.shell.side_effect = [self.new]
        w.request.side_effect = ['{"centering":false}', '{"ready":true}', json.dumps({
            "status": "streaming", "api_tls": {"enabled": True},
            "endpoints": {"rtsp": "rtsps://camera.invalid:322/live"}}), '{"ready":true}']
        self.ports.side_effect = [False, False, False, True, True]
        up.step_verify(w, None, None)
        self.new.socket.sendall.assert_called_once_with(b"killall telnetd\n")
        self.assertEqual(self.ports.call_args_list, [call(w.camera, p) for p in (23, 23, 554, 8080, 322)])

    def test_lost_ack_blocks_retries_and_preserves_recovery(self):
        w = self.work
        self.old.reboot_once.side_effect = up.StepFailed("lost acknowledgement")
        with self.assertRaisesRegex(up.StepFailed, "lost"):
            up.step_reboot(w)
        for step in (up.step_reboot, up.step_flash, up.step_stage):
            with self.assertRaisesRegex(up.StepFailed, "already attempted"):
                step(w)
        self.assertTrue(w.json("reboot-issued.json")["issued"])
        w.shell.assert_called_once()
        w.request.assert_not_called()
        self.old.socket.sendall.assert_not_called()

    def test_no_enable_on_stale_ready_response(self):
        self.work.request.side_effect = ['{"ready":true}', '{"stream":{"uptime_sec":501}}']
        with self.assertRaisesRegex(up.StepFailed, "uptime"):
            up.step_reboot(self.work)
        self.assertEqual(self.work.request.call_args_list, [call("healthz"), call("status")])

    def test_same_boot_after_enable_closes_listener(self):
        self.new.run.side_effect = [OLD]
        with self.assertRaisesRegex(up.StepFailed, "new boot"):
            up.step_reboot(self.work)
        self.new.socket.sendall.assert_called_once_with(b"killall telnetd\n")
        self.assertFalse(self.work.path("new-boot.txt").exists())

    def test_lost_enable_reply_reclaims_listener_without_second_post(self):
        self.ports.side_effect = [False, True, True, False]
        self.work.request.side_effect = ['{"ready":true}', '{"stream":{"uptime_sec":1}}',
                                         up.StepFailed("lost reply")]
        with self.assertRaisesRegex(up.StepFailed, "lost reply"):
            up.step_reboot(self.work)
        self.assertEqual(self.work.request.call_args_list.count(call("maintenance/enable", "POST")), 1)
        self.new.socket.sendall.assert_called_once_with(b"killall telnetd\n")
        self.assertEqual(self.ports.call_count, 4)

    def test_bad_counts_or_sacrificial_block_stop_before_connecting(self):
        w = self.work
        w.path("flash-verified.json").unlink()
        self.patch(up, "BLOCK", new=1)
        padded = b"ab"
        w.path("readback.img").write_bytes(padded)
        for write, count in ((b"abX", 3), (b"ab\0", 2), (b"ab", 2)):
            with self.subTest(write=write, count=count):
                w.path("write.img").write_bytes(write)
                up.write_json(w.path("deployment.json"), {
                    "write_sha256": up.sha256(write), "write_md5": up.md5(write),
                    "padded_sha256": up.sha256(padded), "padded_md5": up.md5(padded),
                    "write_blocks": count, "verify_blocks": 2})
                with self.assertRaisesRegex(up.StepFailed, "block counts"):
                    up.step_flash(w)
        w.shell.assert_not_called()
        self.assertFalse(w.path("flash-issued.json").exists())

    def test_uncertain_flash_never_kills_recovery_shell(self):
        w = self.work
        w.path("flash-verified.json").unlink()
        up.issue_once(w, "flash-issued.json", OLD)
        with self.assertRaises(FileNotFoundError):
            up.step_verify(w, None, None)
        with self.assertRaisesRegex(up.StepFailed, "already attempted"):
            up.step_flash(w)
        w.shell.assert_not_called()
        self.ports.return_value = True
        self.old.run.side_effect = [OLD, "FAILED_DO_NOT_REBOOT"]
        with self.assertRaisesRegex(up.StepFailed, "preserve recovery"):
            up.step_status(w)
        w.shell.assert_called_once_with(readonly=True)
        self.old.socket.sendall.assert_not_called()
        self.old.reboot_once.assert_not_called()
        w.request.assert_not_called()

    def test_status_only_reads_and_never_overwrites_proven_boot(self):
        w = self.work
        up.issue_once(w, "reboot-issued.json", OLD)
        self.ports.return_value = True
        w.shell.side_effect = [self.new, self.new]
        w.request.side_effect = ['{"ready":true}'] * 2
        up.step_status(w)
        self.assertEqual(w.path("new-boot.txt").read_text().strip(), NEW)
        w.path("new-boot.txt").write_text("different")
        with self.assertRaisesRegex(up.StepFailed, "again"):
            up.step_status(w)
        self.assertEqual(w.path("new-boot.txt").read_text(), "different")
        self.assertEqual(w.request.call_args_list, [call("healthz")] * 2)
        self.assertTrue(all(c in (call(BOOT), call("md5sum /dev/mtd6")) for c in self.new.run.call_args_list))
        self.new.socket.sendall.assert_not_called()

    def test_status_cannot_enable_closed_shell(self):
        with self.assertRaisesRegex(up.StepFailed, "cannot confirm"):
            up.step_status(self.work)
        self.work.request.assert_called_once_with("healthz")
        self.work.shell.assert_not_called()

    def test_dropped_verification_session_gets_one_cleanup_connection(self):
        self.ports.side_effect = [True, True, False]
        self.work.shell.side_effect = [self.new]
        broken = Mock()
        broken.socket.sendall.side_effect = BrokenPipeError("session lost")
        up.close_maintenance(self.work, broken)
        broken.close.assert_called_once()
        self.new.socket.sendall.assert_called_once_with(b"killall telnetd\n")
        self.work.request.assert_not_called()

    def test_listener_still_open_is_failure(self):
        self.ports.return_value = True
        self.work.shell.side_effect = [Mock()]
        with self.assertRaisesRegex(up.StepFailed, "still open"):
            up.close_maintenance(self.work, self.new)
        self.new.close.assert_called_once()

    def test_timeout_not_evidence_of_closed_port(self):
        probe = self.real_probe
        self.connect.side_effect = TimeoutError()
        with self.assertRaisesRegex(up.StepFailed, "cannot verify"):
            probe("camera.invalid", 23)
        self.connect.side_effect = ConnectionRefusedError()
        self.assertFalse(probe("camera.invalid", 23))

    real_probe = staticmethod(up.port_open)

    def test_relay_pins_both_runtimes_and_checks_60_frames(self):
        def inspect(pin=PIN, protocol="rtsps"):
            return Mock(stdout=json.dumps([{"Config": {"Env": [
                f"MTX_PATHS_C220_SOURCEFINGERPRINT={pin}",
                f"MTX_PATHS_C220_SOURCE={protocol}://camera.invalid/live"]}}]))

        for runtime in ("docker", "podman"):
            self.run.side_effect = [inspect(":".join(["AB"] * 32)), Mock(stdout="frame=60\n", returncode=0)]
            up.check_relay(self.work, "relay.invalid", None, runtime, "relay.invalid:8554")
            cmd, decode = [c.args[0][-1] for c in self.run.call_args_list[-2:]]
            self.assertEqual(cmd, f"{runtime} inspect c220-rtsps-relay")
            self.assertEqual("docker exec frigate" in decode, runtime == "docker")
            self.assertIn("rtsp://relay.invalid:8554/c220", decode)
            for bad in (inspect("00" * 32), inspect(protocol="rtsp")):
                self.run.side_effect = [bad]
                with self.assertRaises(up.StepFailed):
                    up.check_relay(self.work, "relay.invalid", None, runtime)
            self.run.side_effect = [inspect(), Mock(stdout="frame=59\n", returncode=0)]
            with self.assertRaisesRegex(up.StepFailed, "60-frame"):
                up.check_relay(self.work, "relay.invalid", None, runtime)
        with self.assertRaisesRegex(up.StepFailed, "host:port"):
            up.check_relay(self.work, "relay.invalid", None, "podman", "host:123;exit")


if __name__ == "__main__":
    unittest.main()
