"""Runner cleanup never signals processes outside the selected suite."""
import importlib.util
from pathlib import Path
import signal
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("e2e_runner", Path(__file__).resolve().parents[1] / "runner.py")
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class ScopedCleanupTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.base = Path(self.temporary.name)
        self.node = self.base / "node1"
        self.pid_file = self.node / "script" / "node.pid"
        self.pid_file.parent.mkdir(parents=True)
        self.pid_file.write_text("4242\n")
        self.config = self.base / "cluster.toml"
        self.config.write_text(f'[cluster]\nbase_dir = "{self.base}"\n[[nodes]]\nid = "node1"\nhost = "127.0.0.1"\n')

    @staticmethod
    def process(command="", code=0):
        return subprocess.CompletedProcess([], code, stdout=command, stderr="")

    @patch.object(runner.os, "kill")
    @patch.object(runner.subprocess, "run")
    def test_stale_pid_cannot_kill_unrelated_process(self, run, kill):
        run.return_value = self.process("/other/cluster/bin/gravity_node node\n")
        with self.assertRaisesRegex(RuntimeError, "Refusing to signal"):
            runner.cleanup_cluster(self.config)
        kill.assert_not_called()
        self.assertTrue(self.pid_file.exists())

    @patch.object(runner.os, "kill")
    @patch.object(runner.subprocess, "run")
    def test_stops_only_exact_tracked_binary(self, run, kill):
        run.side_effect = [
            self.process(f"{self.node}/script/../bin/gravity_node node\n"),
            self.process(code=1), self.process(code=1), self.process(code=1),
        ]
        def signal_process(pid, sig):
            if sig == 0:
                raise ProcessLookupError()
        kill.side_effect = signal_process
        runner.cleanup_cluster(self.config)
        signals = [call.args for call in kill.call_args_list if call.args[1] != 0]
        self.assertEqual(signals, [(4242, signal.SIGTERM)])
        self.assertFalse(self.pid_file.exists())
        self.assertTrue(all(call.args[0][0] == "ps" for call in run.call_args_list))

    @patch.object(runner.os, "kill")
    @patch.object(runner.subprocess, "run")
    def test_pid_reuse_during_shutdown_fails_closed(self, run, kill):
        run.side_effect = [
            self.process(f"{self.node}/bin/gravity_node node\n"),
            self.process("/usr/bin/unrelated-service\n"),
        ]
        with self.assertRaisesRegex(RuntimeError, "Refusing to signal"):
            runner.cleanup_cluster(self.config)
        kill.assert_called_once_with(4242, signal.SIGTERM)
        self.assertTrue(self.pid_file.exists())

    @patch.object(runner.shutil, "rmtree")
    @patch.object(runner.os, "kill")
    @patch.object(runner.subprocess, "run")
    def test_alive_mismatch_prevents_suite_directory_deletion(self, run, kill, rmtree):
        run.return_value = self.process("/another/binary/gravity_node node\n")
        with self.assertRaisesRegex(RuntimeError, "Refusing to signal"):
            runner.run_test_suite(self.base)
        kill.assert_not_called()
        rmtree.assert_not_called()
        self.assertTrue(self.pid_file.exists())
        self.assertTrue(self.node.is_dir())

    @patch.object(runner.os, "kill")
    @patch.object(runner.subprocess, "run")
    def test_confirmed_dead_pid_removes_stale_record_without_signalling(self, run, kill):
        run.return_value = self.process(code=1)
        kill.side_effect = ProcessLookupError()
        runner.cleanup_cluster(self.config)
        self.assertFalse(self.pid_file.exists())
        self.assertTrue(self.node.is_dir())
        self.assertTrue(kill.call_args_list)
        self.assertTrue(all(call.args == (4242, 0) for call in kill.call_args_list))

    @patch.object(runner.os, "kill")
    @patch.object(runner.subprocess, "run")
    def test_missing_command_for_alive_pid_preserves_record(self, run, kill):
        run.return_value = self.process(code=1)
        with self.assertRaisesRegex(RuntimeError, "alive but its command is unavailable"):
            runner.cleanup_cluster(self.config)
        kill.assert_called_once_with(4242, 0)
        self.assertTrue(self.pid_file.exists())

    @patch.object(runner.os, "kill")
    @patch.object(runner.subprocess, "run")
    def test_no_pid_file_never_enumerates_processes(self, run, kill):
        self.pid_file.unlink()
        runner.cleanup_cluster(self.config)
        run.assert_not_called()
        kill.assert_not_called()


if __name__ == "__main__":
    unittest.main()
