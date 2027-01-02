"""KohdaLab Control Protocol 1. No automatic replay of instrument commands."""

from __future__ import annotations

import json
import math
import os
import socket
import stat
import threading
import time
import uuid
import weakref
from dataclasses import dataclass, field
from pathlib import Path

VERSION = 1
MAX_DESCRIPTOR = 65536
MAX_RESPONSE = 64 * 1024 * 1024
READ_ONLY = frozenset(
    (
        "describe",
        "operation",
        "status",
        "config",
        "result",
        "plan",
        "output",
        "devices",
        "spectrum",
        "background",
        "preview",
        "shutter",
    )
)


class ControlError(RuntimeError):
    def __init__(
        self,
        message,
        *,
        code="application",
        application_code=None,
        request_id=None,
        outcome_unknown=False,
        job_id=None,
    ):
        super().__init__(message)
        self.code = code
        self.application_code = application_code or code
        self.request_id = request_id
        self.outcome_unknown = outcome_unknown
        self.job_id = job_id


@dataclass(frozen=True)
class Endpoint:
    application: str
    host: str
    port: int
    token: str = field(repr=False)
    instance_id: str = ""
    pid: int = 0
    path: Path | None = None


def _positive(value, name):
    if (
        isinstance(value, bool)
        or not isinstance(value, (int, float))
        or not math.isfinite(value)
        or value <= 0
    ):
        raise ValueError(name + " must be a positive finite number")
    return float(value)


def _home_directory(home, profile, windows, fallback):
    """Choose a nonempty native home variable, then a valid OS fallback."""
    home = home or None
    profile = profile or None
    selected = (profile or home) if windows else (home or profile)
    if selected is not None:
        return Path(selected)
    fallback = Path(fallback())
    if not fallback.is_absolute():
        raise ControlError("User home directory is unavailable", code="validation")
    return fallback


def _directories(application=None) -> list[Path]:
    home = _home_directory(
        os.environ.get("HOME"),
        os.environ.get("USERPROFILE"),
        os.name == "nt",
        Path.home,
    )
    root = home / ".kohdalab"
    applications = ("iv", "trkr", "camera", "shutter", "ple", "slm")
    if application is not None:
        name = application.removeprefix("kohdalab-")
        applications = (name,) if name in applications else ()
    # Legacy paths are read-only discovery fallbacks; new applications write
    # only their own run directory. Explicit directory= remains exact.
    return [root / name / "run" for name in applications] + [
        root / "control",
        root / "run",
    ]


def load_endpoint(path) -> Endpoint:
    path = Path(path)
    with path.open("rb") as stream:
        metadata = os.fstat(stream.fileno())
        if os.name != "nt" and stat.S_IMODE(metadata.st_mode) & 0o077:
            raise ControlError(
                "Control descriptor must be private to its owner", code="authentication"
            )
        data = stream.read(MAX_DESCRIPTOR + 1)
    if len(data) > MAX_DESCRIPTOR:
        raise ControlError("Control descriptor is too large", code="validation")
    try:
        d = json.loads(data)
        if (
            not isinstance(d, dict)
            or type(d.get("control_protocol")) is not int
            or d["control_protocol"] != VERSION
        ):
            raise ValueError("unsupported protocol")
        if d.get("discovery_version") != 1 or d.get("transport") != "tcp-jsonl":
            raise ValueError("unsupported discovery transport")
        if d.get("host") not in ("127.0.0.1", "::1"):
            raise ValueError("endpoint is not loopback")
        if type(d.get("port")) is not int or not 0 < d["port"] < 65536:
            raise ValueError("invalid port")
        if type(d.get("pid")) is not int or d["pid"] <= 0:
            raise ValueError("invalid PID")
        if not isinstance(d.get("application"), str) or not d["application"].startswith(
            "kohdalab-"
        ):
            raise ValueError("invalid application")
        if not isinstance(d.get("token"), str) or not 16 <= len(d["token"]) <= 4096:
            raise ValueError("invalid token")
        uuid.UUID(d["instance_id"])
        return Endpoint(
            d["application"],
            d["host"],
            d["port"],
            d["token"],
            d["instance_id"],
            d["pid"],
            path,
        )
    except (ValueError, TypeError, KeyError) as error:
        raise ControlError(
            "Invalid KohdaLab control descriptor", code="validation"
        ) from error


def _exchange(endpoint, method, payload, timeout):
    request = dict(
        payload,
        method="control." + method,
        control_protocol=VERSION,
        token=endpoint.token,
    )
    request_id = request.get("request_id")
    encoded = (
        json.dumps(request, allow_nan=False, separators=(",", ":")).encode() + b"\n"
    )
    if len(encoded) > 1024 * 1024:
        raise ControlError(
            "Request exceeds the common protocol limit",
            code="validation",
            request_id=request_id,
        )
    try:
        deadline = time.monotonic() + timeout
        with socket.create_connection(
            (endpoint.host, endpoint.port), timeout=timeout
        ) as peer:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Control connection timed out")
            peer.settimeout(remaining)
            peer.sendall(encoded)
            chunks = bytearray()
            newline = -1
            while newline < 0:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("Control response timed out")
                peer.settimeout(remaining)
                part = peer.recv(min(65536, MAX_RESPONSE + 1 - len(chunks)))
                if not part:
                    raise ConnectionError("Incomplete control response")
                chunks.extend(part)
                newline = part.find(b"\n")
                if len(chunks) > MAX_RESPONSE:
                    raise ControlError(
                        "Response exceeds the common protocol limit",
                        code="validation",
                        request_id=request_id,
                        outcome_unknown=method not in READ_ONLY,
                    )
        response = json.loads(chunks.split(b"\n", 1)[0])
    except (OSError, TimeoutError, ValueError) as error:
        raise ControlError(
            "Control response was not confirmed; inspect status/request ID before retrying",
            code="timeout" if isinstance(error, TimeoutError) else "transport",
            request_id=request_id,
            outcome_unknown=method not in READ_ONLY,
        ) from error
    if (
        not isinstance(response, dict)
        or type(response.get("control_protocol")) is not int
        or response["control_protocol"] != VERSION
        or type(response.get("ok")) is not bool
    ):
        raise ControlError(
            "Invalid common control response",
            code="validation",
            request_id=request_id,
            outcome_unknown=method not in READ_ONLY,
        )
    if response.get("request_id") != request_id:
        raise ControlError(
            "Control response request ID mismatch",
            code="validation",
            request_id=request_id,
            outcome_unknown=method not in READ_ONLY,
        )
    if not response["ok"]:
        error = response.get("error")
        if (
            not isinstance(error, dict)
            or not isinstance(error.get("code"), str)
            or not error["code"]
            or not isinstance(error.get("message"), str)
            or not isinstance(error.get("application_code", ""), str)
        ):
            raise ControlError(
                "Malformed control error",
                code="validation",
                request_id=request_id,
                outcome_unknown=method not in READ_ONLY,
            )
        raise ControlError(
            str(error.get("message", "Control request failed")),
            code=str(error.get("code", "application")),
            application_code=error.get("application_code"),
            outcome_unknown=method not in READ_ONLY
            and (
                error["code"]
                not in (
                    "authentication",
                    "busy",
                    "ownership",
                    "unsupported",
                    "validation",
                    "request_id_conflict",
                    "safety",
                )
                or error.get("application_code") in ("transport", "timeout")
            )
            and error.get("application_code") != "expired_before_execution"
            and error.get("execution") != "not_started",
            request_id=request_id,
        )
    if method not in READ_ONLY and not isinstance(response.get("result"), dict):
        raise ControlError(
            "Missing control acknowledgement",
            code="validation",
            request_id=request_id,
            outcome_unknown=True,
        )
    return response.get("result")


def discover(application=None, *, directory=None, probe_timeout=0.25):
    """Find responsive instances; never select one by process/file recency."""
    probe_timeout = _positive(probe_timeout, "probe_timeout")
    endpoints = {}
    directories = (
        [Path(directory)] if directory is not None else _directories(application)
    )
    paths = sorted({path for folder in directories for path in folder.glob("*.json")})
    if len(paths) > 256:
        raise ControlError(
            "Too many discovery files; select an explicit endpoint", code="validation"
        )
    for path in paths:
        try:
            endpoint = load_endpoint(path)
            if application is not None and endpoint.application != application:
                continue
            result = _exchange(endpoint, "describe", {}, probe_timeout)
            if (
                result.get("application") != endpoint.application
                or result.get("control_protocol") != VERSION
            ):
                continue
            endpoints[(endpoint.application, endpoint.instance_id)] = endpoint
        except (OSError, ControlError, ValueError, TypeError, AttributeError):
            continue
    return list(endpoints.values())


def _heartbeat(reference, stop, generation, interval):
    while not stop.wait(interval):
        client = reference()
        if client is None:
            return
        try:
            with client._lock:
                # A release/acquire may have happened after wait() returned
                # but before this worker obtained the client lock. Never send
                # or report an old lease heartbeat in that window.
                if (
                    stop.is_set()
                    or client._heartbeat_stop is not stop
                    or client._heartbeat_generation != generation
                    or client._lease is None
                ):
                    return
                try:
                    client._renew()
                except ControlError as error:
                    # Publish the failure before a waiting invocation gets the lock.
                    if (
                        client._heartbeat_generation == generation
                        and client._heartbeat_stop is stop
                        and not stop.is_set()
                    ):
                        client._heartbeat_error = error
                    return
        finally:
            del client


class ControlClient:
    def __init__(self, application=None, *, endpoint=None, directory=None, timeout=3.0):
        timeout = _positive(timeout, "timeout")
        if endpoint is None:
            matches = discover(application, directory=directory)
            if len(matches) != 1:
                raise ControlError(
                    "Select an explicit endpoint: expected exactly one responsive application",
                    code="validation",
                )
            endpoint = matches[0]
        self.endpoint = (
            endpoint if isinstance(endpoint, Endpoint) else load_endpoint(endpoint)
        )
        if application is not None and self.endpoint.application != application:
            raise ControlError(
                "Endpoint belongs to another application", code="validation"
            )
        self.timeout = float(timeout)
        self.client_id = str(uuid.uuid4())
        self._lease = None
        self._lock = threading.RLock()
        self._query = threading.local()
        self.status_retries = 0
        self._heartbeat_stop = threading.Event()
        self._heartbeat_generation = 0
        self._heartbeat_error = None
        self._description = None
        self._lease_duration = None
        self._lease_deadline = None

    def _renew(self):
        # Called under the generation lock. Never reacquire a lost lease.
        started = time.monotonic()
        limit = self._lease_deadline
        lease = self._lease
        endpoint = self.endpoint
        generation = self._heartbeat_generation
        if limit is None:
            self._call("heartbeat")
            return
        for attempt in range(2):
            if (
                generation != self._heartbeat_generation
                or lease != self._lease
                or self._heartbeat_stop.is_set()
                or endpoint != self.endpoint
            ):
                raise ControlError("Heartbeat superseded", code="ownership")
            try:
                reply = self._call("heartbeat", _until=limit)
            except ControlError as error:
                if (
                    attempt
                    or error.code != "transport"
                    or not isinstance(error.__cause__, OSError)
                    or time.monotonic() >= limit
                ):
                    raise
                continue
            if (
                time.monotonic() >= limit
                or generation != self._heartbeat_generation
                or self._heartbeat_stop.is_set()
                or lease != self._lease
                or not isinstance(reply, dict)
                or reply.get("lease", self._lease) != self._lease
                or reply.get("renewed") is False
                or reply.get("alive") is False
                or not {
                    "kohdalab-shutter": reply.get("alive") is True,
                    "kohdalab-slm": reply.get("renewed") is True,
                    "kohdalab-anneal": reply.get("lease_timeout_seconds")
                    == self._lease_duration,
                }.get(self.endpoint.application, False)
            ):
                raise ControlError("Unconfirmed heartbeat", code="ownership")
            self._lease_deadline = started + self._lease_duration
            return

    def _call(self, method, *, request_id=None, _until=None, **params):
        if any(
            key in params
            for key in (
                "token",
                "method",
                "action",
                "client",
                "client_id",
                "lease",
                "control_protocol",
                "_control_method",
            )
        ):
            raise ControlError("Reserved control field", code="validation")
        method = method.removeprefix("control.")
        if not method or any(c not in "abcdefghijklmnopqrstuvwxyz_" for c in method):
            raise ControlError("Invalid control method", code="validation")
        if method not in READ_ONLY:
            request_id = (
                str(uuid.UUID(str(request_id)))
                if request_id is not None
                else str(uuid.uuid4())
            )
        deadline = time.monotonic() + self.timeout
        if _until is not None:
            deadline = min(deadline, _until)
        job_id = params.get("job_id")
        if not self._lock.acquire(timeout=max(0, deadline - time.monotonic())):
            raise ControlError(
                "Client lock timed out",
                code="timeout",
                request_id=request_id,
                job_id=job_id,
            )
        try:
            if method not in READ_ONLY and method not in (
                "stop",
                "release",
                "heartbeat",
            ):
                if self._heartbeat_error:
                    raise self._heartbeat_error
                if (
                    self._lease is not None
                    and self._lease_deadline is not None
                    and time.monotonic() >= self._lease_deadline
                ):
                    raise ControlError("Local lease deadline expired", code="ownership")
            endpoint = self.endpoint
            payload = dict(params, client_id=self.client_id)
            if self._lease is not None:
                payload["lease"] = self._lease
            if request_id is not None:
                payload["request_id"] = request_id
            if (
                endpoint.application == "kohdalab-anneal"
                and method not in READ_ONLY
                and method != "stop"
            ):
                payload["dispatch_before_ms"] = int(
                    (time.time() + deadline - time.monotonic()) * 1000
                )
            retry = method in ("status", "result", "operation") and bool(
                endpoint.instance_id
            )
            for attempt in range(2):
                if attempt and endpoint.path is not None:
                    try:
                        same = load_endpoint(endpoint.path) == endpoint
                    except (OSError, ControlError):
                        same = False
                    if not same:
                        raise ControlError(
                            "GUI instance changed", code="ownership", job_id=job_id
                        )
                left = deadline - time.monotonic()
                if left <= 0:
                    raise ControlError(
                        "Control deadline expired",
                        code="timeout",
                        request_id=request_id,
                        job_id=job_id,
                    )
                try:
                    value = _exchange(endpoint, method, payload, left)
                except ControlError as error:
                    if (
                        not retry
                        or attempt
                        or error.code not in ("transport", "timeout")
                        or self.endpoint != endpoint
                    ):
                        error.job_id = job_id
                        raise
                    if method == "status":
                        self.status_retries += 1
                    continue
                if time.monotonic() >= deadline or self.endpoint != endpoint:
                    raise ControlError(
                        "Late or stale control response",
                        code="timeout",
                        request_id=request_id,
                        job_id=job_id,
                        outcome_unknown=method not in READ_ONLY,
                    )
                if method in ("status", "result", "operation") and (
                    not isinstance(value, dict)
                    or (method == "result" and value.get("job_id", job_id) != job_id)
                ):
                    raise ControlError(
                        "Invalid control receipt", code="validation", job_id=job_id
                    )
                return value
        finally:
            self._lock.release()

    def describe(self):
        result = self._call("describe")
        if not isinstance(result, dict):
            raise ControlError("Invalid contract description", code="validation")
        if (
            result.get("application") != self.endpoint.application
            or result.get("control_protocol") != VERSION
        ):
            raise ControlError(
                "Application/contract identity mismatch", code="validation"
            )
        self._description = result
        return result

    def status(self):
        return self._call("status")

    def config(self):
        return self._call("config")

    def acquire(self, **policy):
        with self._lock:
            if self._heartbeat_error:
                raise self._heartbeat_error
            started = time.monotonic()
            result = self._call("acquire", **policy)
            lease = result.get("lease")
            if not isinstance(lease, str) or not lease:
                raise ControlError("Acquire did not return a lease", code="validation")
            self._heartbeat_stop.set()
            self._heartbeat_generation += 1
            self._heartbeat_stop = threading.Event()
            # Keep an accepted lease available for explicit cleanup even if
            # the peer returns an invalid heartbeat interval.
            self._lease = lease
            duration = result.get("lease_timeout_seconds", result.get("expires_in"))
            self._lease_duration = self._lease_deadline = None
            if (
                self.endpoint.application
                in ("kohdalab-slm", "kohdalab-shutter", "kohdalab-anneal")
                and type(duration) in (int, float)
                and 0 < duration <= 10
            ):
                self._lease_duration = duration
                self._lease_deadline = started + duration
            interval = result.get("heartbeat_seconds", 1.0)
            if (
                isinstance(interval, bool)
                or not isinstance(interval, (float, int))
                or not math.isfinite(interval)
                or not 0.1 <= interval <= 2.0
            ):
                raise ControlError("Invalid heartbeat interval", code="validation")
            thread = threading.Thread(
                target=_heartbeat,
                args=(
                    weakref.ref(self),
                    self._heartbeat_stop,
                    self._heartbeat_generation,
                    float(interval),
                ),
                daemon=True,
            )
            thread.start()
            return result

    def invoke(self, method, *, request_id=None, **params):
        name = method.removeprefix("control.")
        if (
            self._heartbeat_error
            and name not in READ_ONLY
            and name not in ("stop", "release")
        ):
            raise self._heartbeat_error
        description = self._description or self.describe()
        if "control." + name not in description["methods"]:
            raise ControlError(
                "Operation is not supported by this application", code="unsupported"
            )
        if name not in READ_ONLY and self._lease is None:
            self.acquire()
        return self._call(name, request_id=request_id, **params)

    def operation(self, request_id):
        """Inspect admission in the same GUI without replaying a mutation.

        An acknowledgement is not job completion. Query the returned job_id
        separately. Missing metadata never authorizes a new operation.
        """
        record = self._call("operation", operation_id=str(request_id))
        if (
            record.get("operation_id") != str(request_id)
            or record.get("instance_id") != self.endpoint.instance_id
            or record.get("state") not in ("acknowledged", "unconfirmed")
        ):
            raise ControlError(
                "Invalid operation record",
                code="validation",
                request_id=str(request_id),
                outcome_unknown=True,
            )
        return record

    def result(self, job_id):
        return self._call(
            "result", job_id=str(job_id), _until=getattr(self._query, "deadline", None)
        )

    def _result_until(self, job_id, deadline):
        previous = getattr(self._query, "deadline", None)
        self._query.deadline = deadline
        try:
            return self.result(job_id)
        finally:
            self._query.deadline = previous

    def wait(self, job_id, *, timeout=60.0, poll_interval=0.05):
        timeout = _positive(timeout, "timeout")
        poll_interval = _positive(poll_interval, "poll_interval")
        deadline = time.monotonic() + timeout
        visited = set()
        endpoint = self.endpoint
        while True:
            if self.endpoint != endpoint:
                raise ControlError(
                    "GUI instance changed",
                    code="ownership",
                    job_id=str(job_id),
                    outcome_unknown=True,
                )
            try:
                receipt = self._result_until(job_id, deadline)
            except ControlError as error:
                error.job_id = str(job_id)
                error.outcome_unknown = True
                raise
            linked = receipt.get("linked_job_id")
            if linked and linked != job_id:
                if linked in visited or len(visited) >= 32:
                    raise ControlError("Receipt link cycle", code="validation")
                visited.add(str(job_id))
                job_id = str(linked)
                continue
            if receipt.get("terminal") is True:
                if receipt.get("status") == "error":
                    raise ControlError(
                        "Application job failed; inspect receipt.native for details",
                        code="application",
                        request_id=str(job_id),
                        job_id=str(job_id),
                    )
                return receipt
            # Do not open a socket for a final poll with only a fraction of
            # a scheduling tick left. A connection closed before send can
            # prevent the peer from servicing the subsequent stop and release.
            remaining = deadline - time.monotonic()
            if remaining <= poll_interval + min(0.01, poll_interval):
                if remaining > 0:
                    time.sleep(remaining)
                raise ControlError(
                    "Job wait timed out; job may still run. Use explicit stop/status.",
                    code="timeout",
                    request_id=str(job_id),
                    job_id=str(job_id),
                    outcome_unknown=True,
                )
            time.sleep(min(poll_interval, max(0, deadline - time.monotonic())))

    def stop(self, **params):
        description = self._description or self.describe()
        if "control.stop" not in description["methods"]:
            raise ControlError(
                "This application has no stop operation", code="unsupported"
            )
        if (
            description["safety"].get("stop_requires_lease", True)
            and self._lease is None
        ):
            self.acquire()
        return self._call("stop", **params)

    def stop_and_wait(self, job_id=None, *, timeout=10.0, poll_interval=0.05):
        """Stop and wait for confirmed cleanup.

        With ``job_id``, stop exactly that job and wait for its own terminal
        receipt (required by apps whose stop targets a job, e.g. TRKR). Without
        it, keep the original app-wide stop and global status wait.
        """
        timeout = _positive(timeout, "timeout")
        poll_interval = _positive(poll_interval, "poll_interval")
        if job_id is not None:
            if not isinstance(job_id, str) or not job_id:
                raise ValueError("job_id must be a non-empty string")
            return self._stop_job_and_wait(job_id, timeout, poll_interval)
        self.stop()
        deadline = time.monotonic() + timeout
        while True:
            state = self.status()
            if not state["busy"] and state["cleanup"] in ("verified", "not_required"):
                return state
            if state["phase"] == "error":
                raise ControlError(
                    "Stop cleanup was not confirmed", code="cleanup_unconfirmed"
                )
            if time.monotonic() >= deadline:
                raise ControlError(
                    "Stop acknowledgement is not cleanup confirmation",
                    code="timeout",
                    outcome_unknown=True,
                )
            time.sleep(poll_interval)

    def _stop_job_and_wait(self, job_id, timeout, poll_interval):
        # Terminal receipts are stopped idempotently by the application; the
        # stop ACK itself is never treated as cleanup confirmation, and the
        # single targeted Stop is never repeated.
        self.stop(job_id=job_id)
        return self._follow_job(job_id, time.monotonic() + timeout, poll_interval)

    def _follow_job(self, job_id, deadline, poll_interval):
        """Poll exactly ``job_id`` until completed/stopped with confirmed cleanup.

        A receipt may name the job doing the real work via ``linked_job_id``
        (e.g. a PLE start ACK that completes while acquisition still runs);
        only the final linked receipt can prove cleanup. Links are bounded and
        followed by read-only result queries only.
        """
        current = job_id
        visited = {job_id}
        while True:
            receipt = self.result(current)
            if not isinstance(receipt, dict):
                raise ControlError(
                    "Invalid job receipt", code="validation", request_id=current
                )
            # The requested job may omit its own ID (original contract); a
            # followed link must echo exactly the ID it was reached by.
            if receipt.get("job_id") not in (
                (None, current) if current == job_id else (current,)
            ):
                raise ControlError(
                    "Receipt does not match the requested job",
                    code="validation",
                    request_id=current,
                )
            linked = receipt.get("linked_job_id")
            if linked is not None and linked != current:
                if not isinstance(linked, str) or not linked:
                    raise ControlError(
                        "Invalid linked job ID", code="validation", request_id=current
                    )
                if linked in visited or len(visited) >= 32:
                    raise ControlError(
                        "Receipt link cycle", code="validation", request_id=current
                    )
                visited.add(linked)
                current = linked
                if time.monotonic() >= deadline:
                    raise ControlError(
                        "Stop acknowledgement is not cleanup confirmation",
                        code="timeout",
                        request_id=current,
                        outcome_unknown=True,
                    )
                continue
            if receipt.get("terminal") is True:
                if receipt.get("status") in (
                    "completed",
                    "stopped",
                ) and receipt.get("cleanup") in ("verified", "not_required"):
                    return receipt
                raise ControlError(
                    "Stop cleanup was not confirmed; inspect receipt.native",
                    code="cleanup_unconfirmed",
                    request_id=current,
                )
            if time.monotonic() >= deadline:
                raise ControlError(
                    "Stop acknowledgement is not cleanup confirmation",
                    code="timeout",
                    request_id=current,
                    outcome_unknown=True,
                )
            time.sleep(min(poll_interval, max(0, deadline - time.monotonic())))

    def release(self, *, timeout=10.0, reason=None):
        """Return ownership to the GUI.

        ``reason`` is sent only when given (TRKR accepts ``"disconnect"`` or
        ``"python_error"`` for its ``stop_on_error`` policy); otherwise the
        original cross-application request is unchanged.

        A release reported as ``continuing`` (an active job intentionally keeps
        running under the app's ``on_release`` policy) returns the application's
        evidence unchanged at once, after checking it names the job, that job's
        non-terminal receipt and ``cleanup: "not_required"``. Follow that job
        with ``wait(job_id)``; to stop it, use ``stop_and_wait(job_id)``
        *before* releasing or the GUI's Stop.

        When release requests a job stop, that job's own receipt (following
        bounded links, as in ``stop_and_wait``) must reach completed/stopped
        with confirmed cleanup; global ownership is not awaited, so an
        unrelated new owner neither delays nor fakes it. Without a job, status
        must show not owned, not busy and confirmed cleanup. A timeout or
        unconfirmed cleanup is reported rather than hidden.
        """
        timeout = _positive(timeout, "timeout")
        if reason is not None and (not isinstance(reason, str) or not reason):
            raise ValueError("reason must be a non-empty string")
        with self._lock:
            if self._lease is None:
                return {"released": True, "cleanup": "not_required"}
            if reason is None:
                result = self._call("release")
            else:
                result = self._call("release", reason=reason)
            # Retire the generation while holding the same lock used by the
            # worker. A queued heartbeat cannot observe the old lease after a
            # successful release response and poison voluntary reacquisition.
            self._heartbeat_stop.set()
            self._heartbeat_generation += 1
            if not isinstance(result, dict):
                raise ControlError("Invalid release response", code="validation")
            deadline = time.monotonic() + timeout
            acknowledgement = result
            released = result.get("released") is True
            job_id = result.get("job_id")
            if job_id is not None and (not isinstance(job_id, str) or not job_id):
                raise ControlError("Invalid release job ID", code="validation")
            if released and result.get("continuing") is True:
                # Ownership is returned either way; intentional continuation is
                # not pending release cleanup and never a finished job.
                self._lease = None
                job = result.get("job")
                if (
                    job_id is None
                    or result.get("cleanup") != "not_required"
                    or not isinstance(job, dict)
                    or job.get("job_id") not in (None, job_id)
                    or job.get("terminal") is True
                ):
                    raise ControlError(
                        "Invalid continuing release evidence",
                        code="validation",
                        request_id=job_id,
                    )
                return result
            if job_id is not None and released:
                # Release requested this job's stop and returned ownership;
                # only the job's own receipt can prove its cleanup.
                self._lease = None
                receipt = self._follow_job(job_id, deadline, 0.05)
                return {
                    "released": True,
                    "cleanup": receipt["cleanup"],
                    "job_id": job_id,
                    "job": receipt,
                    # Keep the application's original release evidence.
                    "release": acknowledgement,
                }
            while not (
                released
                and job_id is None
                and result.get("cleanup") in ("verified", "not_required")
            ):
                state = self.status()
                if (
                    job_id is None
                    and state["ownership"].get("owned") is False
                    and state.get("busy") is False
                    and state["cleanup"] in ("verified", "not_required")
                ):
                    result = {
                        "released": True,
                        "cleanup": state["cleanup"],
                        "native": state,
                        # Keep the application's original release evidence.
                        "release": acknowledgement,
                    }
                    break
                if state["phase"] == "error":
                    raise ControlError(
                        "Release cleanup was not confirmed", code="cleanup_unconfirmed"
                    )
                if time.monotonic() >= deadline:
                    raise ControlError(
                        "Release is still pending", code="timeout", outcome_unknown=True
                    )
                time.sleep(0.05)
            self._lease = None
            return result

    def _error_release_reason(self):
        # Send an error release reason to apps advertising a stop_on_error
        # policy. Peers that already stop on release may ignore it.
        try:
            description = self._description or self.describe()
            defaults = description["safety"]["stop_policy_defaults"]
        except (ControlError, KeyError, TypeError):
            return None
        if isinstance(defaults, dict) and "stop_on_error" in defaults:
            return "python_error"
        return None

    def close(self, *, reason=None):
        try:
            return self.release(reason=reason)
        finally:
            self._heartbeat_stop.set()

    def __enter__(self):
        self.acquire()
        return self

    def __exit__(self, exc_type, exc, tb):
        try:
            if exc_type is None:
                self.close()
            else:
                self.close(reason=self._error_release_reason())
        except ControlError as cleanup_error:
            if exc_type is None:
                raise
            raise cleanup_error from exc
        return False
