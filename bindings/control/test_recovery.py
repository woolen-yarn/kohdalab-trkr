import json
import time
import unittest
import uuid
from unittest.mock import patch

import kohdalab_control as sdk


class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.client = sdk.ControlClient(
            endpoint=sdk.Endpoint(
                "kohdalab-shutter", "127.0.0.1", 1, str(uuid.uuid4()), str(uuid.uuid4())
            )
        )

    def test_ambiguous_mutations_are_never_replayed(self):
        for error in (
            None,
            {},
            "bad",
            {"code": "timeout", "message": "late"},
            {"code": "transport", "message": "lost"},
        ):
            rid = str(uuid.uuid4())
            with patch.object(sdk.socket, "create_connection") as connect:
                peer = connect.return_value.__enter__.return_value
                peer.recv.return_value = (
                    json.dumps(
                        dict(control_protocol=1, request_id=rid, ok=False, error=error)
                    ).encode()
                    + b"\n"
                )
                with self.assertRaises(sdk.ControlError) as caught:
                    self.client._call("toggle", request_id=rid)
                self.assertEqual(caught.exception.request_id, rid)
                self.assertTrue(caught.exception.outcome_unknown)
                peer.sendall.assert_called_once()

    def test_read_retry_keeps_instance_job_and_deadline(self):
        with patch.object(
            sdk,
            "_exchange",
            side_effect=[
                sdk.ControlError("EOF", code="transport"),
                {"terminal": True, "job_id": "a", "status": "completed"},
            ],
        ) as exchange:
            self.assertEqual(self.client.wait("a", timeout=0.5)["job_id"], "a")
            first, second = (call.args for call in exchange.call_args_list)
            self.assertEqual(first[:3], second[:3])
            self.assertLessEqual(second[3], first[3])
            self.assertLessEqual(first[3], 0.5)

    def test_wait_does_not_start_a_partial_final_poll(self):
        with (
            patch.object(
                self.client, "result", return_value={"terminal": False}
            ) as poll,
            patch.object(sdk.time, "monotonic", side_effect=[0.0, 0.189]),
            patch.object(sdk.time, "sleep") as sleep,
        ):
            with self.assertRaises(sdk.ControlError) as caught:
                self.client.wait("a", timeout=0.2, poll_interval=0.01)
            self.assertEqual(caught.exception.code, "timeout")
            self.assertEqual(caught.exception.job_id, "a")
            poll.assert_called_once_with("a")
            self.assertAlmostEqual(sleep.call_args.args[0], 0.011)

    def test_failed_wait_retains_job(self):
        with patch.object(
            sdk, "_exchange", side_effect=sdk.ControlError("EOF", code="transport")
        ) as exchange:
            with self.assertRaises(sdk.ControlError) as caught:
                self.client.wait("a")
            self.assertEqual(caught.exception.job_id, "a")
            self.assertEqual(exchange.call_count, 2)

    def test_replaced_instance_blocks_retry(self):
        def restart(*args):
            self.client.endpoint = sdk.Endpoint(
                "kohdalab-shutter", "127.0.0.1", 2, str(uuid.uuid4()), str(uuid.uuid4())
            )
            raise sdk.ControlError("EOF", code="transport")

        with patch.object(sdk, "_exchange", side_effect=restart) as exchange:
            with self.assertRaises(sdk.ControlError):
                self.client.status()
            exchange.assert_called_once()

    def test_heartbeat_cannot_restore_expired_lease(self):
        self.client._lease = str(uuid.uuid4())
        self.client._lease_deadline = time.monotonic() - 1
        with patch.object(sdk, "_exchange") as exchange:
            with self.assertRaises(sdk.ControlError):
                self.client._renew()
            exchange.assert_not_called()

    def test_heartbeat_rechecks_only_the_current_lease(self):
        self.client._lease = str(uuid.uuid4())
        self.client._lease_duration = 10
        self.client._lease_deadline = time.monotonic() + 1
        lost = sdk.ControlError("EOF", code="transport")
        lost.__cause__ = ConnectionError()
        with patch.object(
            sdk, "_exchange", side_effect=[lost, {"alive": True}]
        ) as exchange:
            self.client._renew()
            self.assertEqual(exchange.call_count, 2)
            for call in exchange.call_args_list:
                self.assertEqual(call.args[1], "heartbeat")
                self.assertEqual(call.args[2]["lease"], self.client._lease)
                self.assertLessEqual(call.args[3], 1)

    def test_anneal_transmits_dispatch_deadline(self):
        self.client.endpoint = sdk.Endpoint(
            "kohdalab-anneal", "127.0.0.1", 1, str(uuid.uuid4()), str(uuid.uuid4())
        )
        with patch.object(sdk, "_exchange", return_value={}) as exchange:
            self.client._call("run")
            remaining = (
                exchange.call_args.args[2]["dispatch_before_ms"] - time.time() * 1000
            )
            self.assertGreater(remaining, 0)
            self.assertLessEqual(remaining, 3000)

    def test_lookup_is_read_only_and_reports_status_retries(self):
        lost = sdk.ControlError("EOF", code="transport")
        with patch.object(
            sdk,
            "_exchange",
            side_effect=[
                lost,
                {"phase": "ready"},
                {
                    "operation_id": "original",
                    "instance_id": self.client.endpoint.instance_id,
                    "state": "acknowledged",
                    "job_id": "saved",
                },
            ],
        ) as exchange:
            self.client.status()
            self.assertEqual(self.client.status_retries, 1)
            self.assertEqual(self.client.operation("original")["job_id"], "saved")
            self.assertEqual(
                [c.args[1] for c in exchange.call_args_list],
                ["status", "status", "operation"],
            )
            self.assertEqual(exchange.call_args.args[2]["operation_id"], "original")
            self.assertNotIn("request_id", exchange.call_args.args[2])

    def test_operation_cannot_accept_a_restarted_gui(self):
        record = {
            "operation_id": "original",
            "instance_id": "other",
            "state": "acknowledged",
            "job_id": "saved",
        }
        with patch.object(sdk, "_exchange", return_value=record) as exchange:
            with self.assertRaises(sdk.ControlError):
                self.client.operation("original")
            exchange.assert_called_once()
