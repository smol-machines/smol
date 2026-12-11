"""Pure-unit tests — no VM boot, no network. Mirrors the Node ``test/unit.ts``."""

import json
import os
import sys
import tempfile
from types import SimpleNamespace
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

from smol.errors import (  # noqa: E402
    ExecutionError,
    InvalidConfigError,
    SmolError,
    wrap_native_error,
)
from smol.rollout import RolloutClient, RolloutError, adapter_sha256  # noqa: E402
from smol import transport as transport_module  # noqa: E402
from smol import machine as machine_module  # noqa: E402
from smol.types import MachineSizes, PublishedPort  # noqa: E402
from smol.transport import (  # noqa: E402
    _cli_config_api_key,
    _encode_path,
    _native_config,
    resolve_network,
)
from smol.types import (  # noqa: E402
    ConnectOptions,
    EgressInterceptor,
    ExecResult,
    MachineConfig,
    MountSpec,
    ResourceSpec,
)


def test_local_machine_list_reads_shared_db_without_starting_machines():
    records = [
        SimpleNamespace(
            name="one", state="stopped", labels={"project": "a"},
            image="python:3.12-alpine", persistent=True, branchable=False,
            created_at=1_700_000_000, detached=True, pid=None,
            cpus=2, memory_mib=2048, storage_gib=8, ports=[(18080, 3000, "tcp"), (17777, 7777, "udp")],
        ),
        SimpleNamespace(
            name="two", state="running", labels={"project": "b"},
            image=None, persistent=False, branchable=True,
            created_at=1_700_000_001, detached=False, pid=4242,
            cpus=4, memory_mib=8192, storage_gib=20, ports=[],
        ),
    ]
    native = SimpleNamespace(Machine=SimpleNamespace(list=mock.Mock(return_value=records)))
    with mock.patch.object(transport_module, "_load_native", return_value=native):
        all_machines = machine_module.Machine.list(ConnectOptions(target="local"))
        filtered = machine_module.Machine.list(
            ConnectOptions(target="local"), {"project": "a"}
        )

    assert [machine.id for machine in all_machines] == ["one", "two"]
    assert [machine.name for machine in filtered] == ["one"]
    assert filtered[0].state == "stopped" and filtered[0].persistent
    assert filtered[0].created_at.startswith("2023-")
    assert not all_machines[1].persistent and all_machines[1].branchable
    assert filtered[0].detached and not all_machines[1].detached
    assert all_machines[1].pid == 4242 and filtered[0].pid is None
    assert filtered[0].resources == MachineSizes(cpus=2, memory_mib=2048, storage_gib=8)
    assert filtered[0].ports == [
        PublishedPort(guest=3000, host=18080, protocol="tcp"),
        PublishedPort(guest=7777, host=17777, protocol="udp"),
    ]
    assert all_machines[1].ports == []
    native.Machine.list.assert_called_with()


def test_native_config_forwards_detach():
    assert _native_config("m", MachineConfig(detach=True))["detached"] is True
    assert _native_config("m", MachineConfig())["detached"] is False


def test_native_config_persists_local_labels_for_listing():
    cfg = MachineConfig(labels={"project": "agents", "cased-sandboxes": "true"})
    assert _native_config("m", cfg)["labels"] == cfg.labels
    assert "labels" not in _native_config("m", MachineConfig())


def test_local_create_passes_data_dir_to_native_initialization():
    class FakeMachine:
        def __init__(self, config):
            self.name = config["name"]

        def start(self):
            pass

    native = SimpleNamespace(Machine=FakeMachine)
    with mock.patch.object(transport_module, "_load_native", return_value=native) as load, \
         mock.patch.object(transport_module, "_wait_for_execution"):
        transport_module.make_transport(
            MachineConfig(data_dir="/tmp/smol-isolated", wait_for_ports=False),
            ConnectOptions(target="local"),
        )
    load.assert_called_once_with("/tmp/smol-isolated")


def test_cloud_rejects_local_data_dir_before_network_call():
    try:
        transport_module.make_transport(
            MachineConfig(image="alpine", data_dir="/tmp/smol-isolated"),
            ConnectOptions(target="cloud", api_key="test"),
        )
    except SmolError as error:
        assert error.code == "NOT_SUPPORTED"
        assert "data_dir is local-only" in str(error)
    else:
        raise AssertionError("cloud create accepted a local data directory")


def test_local_machine_list_preserves_native_error_code():
    native = SimpleNamespace(
        Machine=SimpleNamespace(list=mock.Mock(side_effect=RuntimeError("[STORAGE_ERROR] database busy")))
    )
    with mock.patch.object(transport_module, "_load_native", return_value=native):
        try:
            machine_module.Machine.list(ConnectOptions(target="local"))
        except SmolError as error:
            assert error.code == "STORAGE_ERROR"
        else:
            raise AssertionError("native list failure was swallowed")


def test_local_interceptor_forwarded_on_create_reconnect_and_restart():
    binding = EgressInterceptor("127.0.0.1:9000", "a5" * 32)
    calls = []

    class FakeMachine:
        def __init__(self, config):
            self.name = config["name"]

        def start(self, address=None, token=None):
            calls.append(("start", address, token))

        def state(self):
            return "frozen"

        @staticmethod
        def connect(name, address=None, token=None):
            calls.append(("connect", name, address, token))
            return FakeMachine({"name": name})

    with mock.patch.object(transport_module, "_load_native", return_value=SimpleNamespace(Machine=FakeMachine)), \
         mock.patch.object(transport_module.LocalTransport, "wait_until_ready"), \
         mock.patch.object(transport_module, "_wait_for_execution"):
        local = transport_module.make_transport(
            MachineConfig(name="intercepted", network=True, egress_interceptor=binding),
            ConnectOptions(target="local"),
        )
        local.start()
        transport_module.connect_transport(
            "intercepted", ConnectOptions(target="local", egress_interceptor=binding)
        )

    assert calls == [
        ("start", binding.address, binding.token),
        ("start", binding.address, binding.token),
        ("connect", "intercepted", binding.address, binding.token),
    ]
    assert binding.token not in repr(binding)
    assert binding.token not in repr(MachineConfig(egress_interceptor=binding))


def test_local_resume_gives_the_interceptor_binding_again():
    """A pause never saves the binding, so resume passes the handle's own, or a
    fresh one the caller brings (and keeps it). The cloud refuses one."""
    binding = EgressInterceptor("127.0.0.1:9000", "a5" * 32)
    rotated = EgressInterceptor("127.0.0.1:9000", "b6" * 32)
    calls = []

    class FakeMachine:
        def resume(self, address=None, token=None):
            calls.append((address, token))

    with mock.patch.object(transport_module.LocalTransport, "wait_until_ready"):
        plain = transport_module.LocalTransport(FakeMachine(), cleanup_on_exit=False)
        plain.resume()
        bound = transport_module.LocalTransport(FakeMachine(), cleanup_on_exit=False, interceptor=binding)
        bound.resume()
        bound.resume(interceptor=rotated)
        bound.resume()

    assert calls == [
        (None, None),
        (binding.address, binding.token),
        (rotated.address, rotated.token),
        (rotated.address, rotated.token),
    ]
    cloud = transport_module.CloudTransport.__new__(transport_module.CloudTransport)
    try:
        cloud.resume(interceptor=binding)
    except transport_module.NotSupportedError:
        pass
    else:
        raise AssertionError("the cloud accepted a local-only interceptor on resume")


def test_connect_to_paused_local_machine_does_not_wait_for_agent():
    class FakeMachine:
        @staticmethod
        def connect(name):
            return FakeMachine()

        def state(self):
            return "paused"

    with mock.patch.object(transport_module, "_load_native", return_value=SimpleNamespace(Machine=FakeMachine)), \
         mock.patch.object(transport_module.LocalTransport, "wait_until_ready", side_effect=AssertionError("paused VM is not ready")), \
         mock.patch.object(transport_module, "_wait_for_execution", side_effect=AssertionError("paused VM cannot exec")):
        for wait_for_ports in (True, False):
            attached = transport_module.connect_transport(
                "saved", ConnectOptions(target="local", wait_for_ports=wait_for_ports)
            )
            assert attached.state() == "paused"


def test_cloud_rejects_local_interceptor_before_network_call():
    binding = EgressInterceptor("127.0.0.1:9000", "a5" * 32)
    try:
        transport_module.make_transport(
            MachineConfig(image="alpine", egress_interceptor=binding),
            ConnectOptions(target="cloud", api_key="test"),
        )
    except Exception as error:
        assert "local-only" in str(error)
    else:
        raise AssertionError("cloud create accepted a local interceptor")


def test_wrap_parses_bracketed_code():
    e = wrap_native_error(RuntimeError("[KVM_UNAVAILABLE] /dev/kvm missing"))
    assert e.code == "KVM_UNAVAILABLE"
    assert e.message == "/dev/kvm missing"


def test_wrap_unbracketed_falls_back():
    e = wrap_native_error(RuntimeError("boom"))
    assert e.code == "SMOLVM_ERROR"
    assert e.message == "boom"


def test_wrap_multiline_after_code():
    e = wrap_native_error(RuntimeError("[X] line1\nline2"))
    assert e.code == "X"
    assert e.message == "line1\nline2"


def test_wrap_passes_through_smolerror():
    orig = SmolError("CUSTOM", "already typed")
    assert wrap_native_error(orig) is orig


def test_encode_path_keeps_separators():
    assert _encode_path("/tmp/a/b.txt") == "/tmp/a/b.txt"


def test_encode_path_escapes_unsafe():
    assert _encode_path("/tmp/my file.txt") == "/tmp/my%20file.txt"
    assert _encode_path("/a/b?c#d") == "/a/b%3Fc%23d"
    assert _encode_path("/a/100%done") == "/a/100%25done"


def test_connect_bridge_root_path_has_no_trailing_slash():
    from smol.transport import CloudTransport

    c = CloudTransport("https://x", "smk_k", "mID", "n")
    base = "https://x/v1/machines/mID/connect/8080"
    # A bare root ("/", "", or no path) must NOT add a trailing slash — the
    # control routes `connect/<port>` but `connect/<port>/` matches no route.
    assert c.endpoint(8080).http_url == base
    assert c.endpoint(8080, "/").http_url == base
    assert c.endpoint(8080, "").http_url == base
    # A real sub-path is appended (leading slashes stripped, no double slash).
    assert c.endpoint(8080, "/index.html").http_url == base + "/index.html"
    assert c.endpoint(8080, "index.html").http_url == base + "/index.html"
    assert c.endpoint(8080, "//a/b").http_url == base + "/a/b"


def test_exec_result_helpers():
    ok = ExecResult(exit_code=0, stdout="hi\n", stderr="")
    assert ok.success is True
    assert ok.output == "hi\n"
    assert ok.assert_success() is ok

    bad = ExecResult(exit_code=7, stdout="", stderr="nope")
    assert bad.success is False
    assert bad.output == "nope"
    try:
        bad.assert_success(["false"])
        raise AssertionError("should have raised")
    except ExecutionError as e:
        assert e.exit_code == 7
        assert e.stderr == "nope"


def test_exec_result_truncation_defaults_false():
    r = ExecResult(exit_code=0, stdout="", stderr="")
    assert r.stdout_truncated is False
    assert r.stderr_truncated is False


def test_cli_config_api_key_fallback():
    import os
    import tempfile

    old = os.environ.get("XDG_CONFIG_HOME")
    try:
        with tempfile.TemporaryDirectory() as d:
            os.environ["XDG_CONFIG_HOME"] = d
            # No config file at all → no key.
            assert _cli_config_api_key() is None
            cfg = Path(d) / "smolvm"
            cfg.mkdir()
            (cfg / "config.toml").write_text(
                '[images]\ndefault_registry = "docker.io"\n\n'
                '[cloud]\nendpoint = "https://api.example"\napi_key = "smk_from_cli"\n'
            )
            assert _cli_config_api_key() == "smk_from_cli"
            # An api_key OUTSIDE the [cloud] section must not match.
            (cfg / "config.toml").write_text('[other]\napi_key = "smk_wrong"\n')
            assert _cli_config_api_key() is None
            # An empty key counts as absent.
            (cfg / "config.toml").write_text('[cloud]\napi_key = ""\n')
            assert _cli_config_api_key() is None
            # Malformed TOML elsewhere falls back to the line parse (also the
            # 3.9/3.10 path, where tomllib is unavailable).
            (cfg / "config.toml").write_text('[cloud]\napi_key = "smk_line"\n[broken\n')
            assert _cli_config_api_key() == "smk_line"
    finally:
        if old is None:
            os.environ.pop("XDG_CONFIG_HOME", None)
        else:
            os.environ["XDG_CONFIG_HOME"] = old


def test_native_config_forwards_credentials_with_their_value():
    from smol import CredentialSpec

    cfg = MachineConfig(
        credentials=[
            CredentialSpec(
                name="notion",
                env_var="NOTION_API_KEY",
                hosts=["api.notion.com", "files.notion.com"],
                value="secret_x",
            ),
            CredentialSpec(
                name="github", env_var="GITHUB_TOKEN", hosts=["api.github.com"], methods=["GET", "HEAD"]
            ),
        ]
    )
    assert _native_config("m", cfg)["credentials"] == [
        {
            "name": "notion",
            "env_var": "NOTION_API_KEY",
            "hosts": ["api.notion.com", "files.notion.com"],
            "methods": None,
            "value": "secret_x",
        },
        {
            "name": "github",
            "env_var": "GITHUB_TOKEN",
            "hosts": ["api.github.com"],
            "methods": ["GET", "HEAD"],
            "value": None,
        },
    ]
    assert "credentials" not in _native_config("m", MachineConfig())


def test_a_credential_value_never_shows_in_repr():
    from smol import CredentialSpec

    spec = CredentialSpec(name="n", env_var="K", hosts=["h"], value="secret_x")
    assert "secret_x" not in repr(spec)
    assert "secret_x" not in repr(MachineConfig(credentials=[spec]))


def test_native_config_forwards_gpu():
    cfg = MachineConfig(resources=ResourceSpec(gpu=True, gpu_vram_mib=512))
    res = _native_config("m", cfg)["resources"]
    assert res["gpu"] is True
    assert res["gpu_vram_mib"] == 512


def test_native_config_omits_gpu_when_unset():
    cfg = MachineConfig(resources=ResourceSpec(cpus=2))
    res = _native_config("m", cfg)["resources"]
    assert "gpu" not in res
    assert "gpu_vram_mib" not in res


def test_native_config_forwards_scoped_egress():
    cfg = MachineConfig(
        resources=ResourceSpec(
            network=True,
            allow_cidrs=["10.0.0.0/8"],
            allow_hosts=["api.example.com"],
        )
    )
    res = _native_config("m", cfg)["resources"]
    assert res["allowed_cidrs"] == ["10.0.0.0/8"]
    assert res["allowed_hosts"] == ["api.example.com"]


def test_native_config_forwards_image():
    cfg = MachineConfig(image="python:3.12-slim")
    assert _native_config("m", cfg)["image"] == "python:3.12-slim"


def test_native_config_omits_image_when_unset():
    assert "image" not in _native_config("m", MachineConfig())


def test_native_config_forwards_forkable_lifecycle():
    assert _native_config("m", MachineConfig(forkable=True))["forkable"] is True
    assert _native_config("m", MachineConfig())["forkable"] is False


def test_branchable_is_primary_and_lifecycle_aliases_remain_compatible():
    assert _native_config("m", MachineConfig(branchable=True))["forkable"] is True
    assert (
        _native_config("m", MachineConfig(branchable=False, forkable=True))["forkable"]
        is False
    )
    assert _native_config("m", MachineConfig(checkpoint=True))["forkable"] is True


def test_borrowed_local_transport_is_not_stopped_at_interpreter_exit():
    class Inner:
        name = "checkpoint"

    borrowed = transport_module.LocalTransport(Inner(), cleanup_on_exit=False)
    assert borrowed not in transport_module._live_local

    owned = transport_module.LocalTransport(Inner())
    assert owned in transport_module._live_local
    transport_module._live_local.discard(owned)


def test_connect_preserves_frozen_checkpoint_without_readiness_wait():
    class Inner:
        name = "checkpoint"

        @staticmethod
        def state():
            return "frozen"

    class NativeMachine:
        @staticmethod
        def connect(name):
            assert name == "checkpoint"
            return Inner()

    class Native:
        Machine = NativeMachine

    with (
        mock.patch.object(transport_module, "_load_native", return_value=Native),
        mock.patch.object(
            transport_module,
            "_wait_for_execution",
            side_effect=AssertionError(
                "a frozen fork source must not wait for its agent"
            ),
        ),
    ):
        connected = transport_module.connect_transport(
            "checkpoint", ConnectOptions(target="local")
        )
    assert connected.state() == "frozen"


def test_local_connect_waits_for_agent_without_waiting_for_application_ports():
    class Inner:
        name = "service-not-started"

        @staticmethod
        def state():
            return "running"

        @staticmethod
        def guest_ports():
            return [8000]

        @staticmethod
        def host_port(port):
            return 48374

    class Native:
        Machine = SimpleNamespace(connect=lambda name: Inner())

    with (
        mock.patch.object(transport_module, "_load_native", return_value=Native),
        mock.patch.object(transport_module.LocalTransport, "wait_until_ready", side_effect=AssertionError("listener not ready")),
        mock.patch.object(transport_module, "_wait_for_execution") as wait_for_agent,
    ):
        transport_module.connect_transport("service-not-started", ConnectOptions(target="local", wait_for_ports=False))
    wait_for_agent.assert_called_once()


def test_local_connect_keeps_port_readiness_by_default():
    class Inner:
        name = "service-not-started"

        @staticmethod
        def state():
            return "running"

    class Native:
        Machine = SimpleNamespace(connect=lambda name: Inner())

    with (
        mock.patch.object(transport_module, "_load_native", return_value=Native),
        mock.patch.object(transport_module.LocalTransport, "wait_until_ready") as wait_for_ports,
        mock.patch.object(transport_module, "_wait_for_execution", side_effect=AssertionError("opt-in only")),
    ):
        transport_module.connect_transport("service-not-started", ConnectOptions(target="local"))
    wait_for_ports.assert_called_once()


def test_local_checkpoint_forwards_store_and_reports_reuse():
    calls = []

    class Inner:
        name = "source"

        @staticmethod
        def checkpoint(output, store):
            calls.append((output, store))
            return SimpleNamespace(
                size_bytes=123,
                reused_bytes=456,
                source_pause_ms=7.0,
                elapsed_ms=8.0,
            )

    with tempfile.TemporaryDirectory() as root:
        transport = transport_module.LocalTransport(Inner(), cleanup_on_exit=False)
        output = str(Path(root) / "point")
        store = str(Path(root) / "store")
        checkpoint = transport.checkpoint(output, store=store)
        assert calls == [(os.path.abspath(output), os.path.abspath(store))]
        assert checkpoint.size_bytes == 123
        assert checkpoint.reused_bytes == 456


def test_cloud_checkpoint_rejects_local_store_without_network_call():
    transport = transport_module.CloudTransport("https://x", "smk_k", "mID", "name")
    try:
        transport.checkpoint(store="./store")
        raise AssertionError("cloud capture accepted a local checkpoint store")
    except InvalidConfigError:
        pass


def test_checkpoint_store_management_uses_native_engine():
    calls = []

    class NativeMachine:
        @staticmethod
        def export_checkpoint(source, output):
            calls.append(("export", source, output))
            return 100

        @staticmethod
        def prune_checkpoint_store(store):
            calls.append(("prune", store))
            return 25

    with tempfile.TemporaryDirectory() as root:
        source = str(Path(root) / "source")
        output = str(Path(root) / "point.smolcheckpoint")
        store = str(Path(root) / "store")
        with mock.patch.object(
            machine_module, "_load_native", return_value=SimpleNamespace(Machine=NativeMachine)
        ):
            assert machine_module.Machine.export_checkpoint(source, output) == 100
            assert machine_module.Machine.prune_checkpoint_store(store) == 25
    assert calls == [
        ("export", os.path.abspath(source), os.path.abspath(output)),
        ("prune", os.path.abspath(store)),
    ]


def test_native_config_forwards_image_workload_env_and_workdir():
    cfg = MachineConfig(
        image="example/service:latest",
        command=["python", "-m", "service"],
        env={"SESSION": "golden"},
        workdir="/workspace",
    )
    native = _native_config("m", cfg)
    assert native["command"] == ["python", "-m", "service"]
    assert native["env"] == {"SESSION": "golden"}
    assert native["workdir"] == "/workspace"


def test_native_config_forwards_staged_mount_mode():
    cfg = MachineConfig(
        mounts=[MountSpec(source="/host/work", target="/work", staged=True)]
    )
    assert _native_config("m", cfg)["mounts"] == [
        {
            "source": "/host/work",
            "target": "/work",
            "read_only": False,
            "staged": True,
        }
    ]


def test_rollout_adapter_digest_matches_engine_contract():
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        (root / "adapter_config.json").write_bytes(b"{}")
        (root / "adapter_model.safetensors").write_bytes(b"weights")
        assert adapter_sha256(root) == (
            "26d1c7593b9650cb489a9a1fe2fad9def32c75ec2685cf8261c3c0fa3b73e315"
        )


def test_rollout_job_preserves_token_prompts_and_sampling():
    client = RolloutClient("http://127.0.0.1:8080/api/v1", "qwen")
    job = client.job(
        idempotency_key="policy-a-step-4",
        policy="policy-a",
        version="step-4",
        prompts=[[1, 2, 3]],
        max_tokens=64,
        temperature=0.8,
        top_p=0.95,
    )
    assert job["prompts"] == [{"tokenIds": [1, 2, 3]}]
    assert job["sampling"] == {
        "n": 1,
        "maxTokens": 64,
        "temperature": 0.8,
        "topP": 0.95,
    }


def test_rollout_ensure_rejects_different_existing_config():
    class ExistingClient(RolloutClient):
        def _request(self, method, path, body=None):
            if method == "POST":
                raise RolloutError(409, "CONFLICT", "already exists")
            return {
                "backend": "vllm",
                "endpoint": "http://127.0.0.1:8000",
                "adapterRoot": "/adapters",
                "fallbackPool": None,
                "maxConcurrentRequests": 8,
                "maxQueueDepth": 256,
                "requestTimeoutSecs": 300,
            }

    client = ExistingClient("http://127.0.0.1:8080/api/v1", "qwen")
    try:
        client.ensure_vllm_executor(
            endpoint="http://127.0.0.1:8000",
            adapter_root="/adapters",
            max_concurrent_requests=32,
        )
        raise AssertionError("should reject a different existing configuration")
    except RolloutError as error:
        assert error.code == "CONFLICT"


def test_rollout_ensure_registers_device_adapter_socket():
    class CapturingClient(RolloutClient):
        def _request(self, method, path, body=None):
            assert method == "POST"
            assert path == "/rollout-executors"
            return body

    client = CapturingClient("http://127.0.0.1:8080/api/v1", "qwen")
    result = client.ensure_vllm_executor(
        endpoint="http://127.0.0.1:8000",
        adapter_root="/adapters",
        device_adapter_socket="/run/smolvm/device-lora.sock",
    )
    assert result["deviceAdapterSocket"] == "/run/smolvm/device-lora.sock"


def test_rollout_device_policy_normalizes_token_and_retries_ambiguity():
    class RetryingClient(RolloutClient):
        def __init__(self):
            super().__init__("http://127.0.0.1:8080/api/v1", "qwen")
            self.calls = []

        def _request(self, method, path, body=None):
            self.calls.append((method, path, body))
            if len(self.calls) == 1:
                raise RolloutError(0, "UNAVAILABLE", "response lost")
            return {"source": "device"}

    client = RetryingClient()
    result = client.publish_device_policy(
        "policy-a", "step-4", bytes(range(32)), retain_previous=True
    )
    assert result == {"source": "device"}
    assert len(client.calls) == 2
    assert client.calls[0] == client.calls[1]
    method, path, body = client.calls[0]
    assert method == "POST"
    assert path == "/rollout-executors/qwen/device-policies"
    assert body == {
        "policy": "policy-a",
        "version": "step-4",
        "tensorBundleToken": bytes(range(32)).hex(),
        "retainPrevious": True,
    }


def test_rollout_device_policy_rejects_invalid_token():
    client = RolloutClient("http://127.0.0.1:8080/api/v1", "qwen")
    for token in (b"short", "z" * 64, "00" * 31):
        try:
            client.publish_device_policy("policy", "version", token)
            raise AssertionError("should reject an invalid token")
        except ValueError:
            pass


class RecordingRolloutClient(RolloutClient):
    def __init__(self, **options):
        super().__init__("http://127.0.0.1:8080/api/v1", "qwen", **options)
        self.recorded = None

    def _request(self, method, path, body=None):
        self.recorded = (method, path, body)
        return {"ok": True}


def test_rollout_discovers_lease_and_authenticates_without_arguments():
    with tempfile.TemporaryDirectory() as directory:
        assignment = Path(directory) / "fork-env"
        assignment.write_text(
            "SMOLVM_ROLLOUT_URL=http://100.96.0.1:10081/api/v1/rollout-executors/fused\n"
            "SMOLVM_ROLLOUT_TOKEN=lease-id.secret\n"
            "SMOLVM_ROLLOUT_EXECUTOR=fused\n"
            "SMOLVM_ROLLOUT_POLICY=experiment-a\n"
            "SMOLVM_FORK_BATCH_ID=batch-a\n"
            "SMOLVM_FORK_BATCH_SIZE=2\n",
            encoding="utf-8",
        )
        with mock.patch.dict(os.environ, {}, clear=True):
            client = RolloutClient(fork_env_path=assignment)
        assert client.api_url == "http://100.96.0.1:10081/api/v1"
        assert client.executor == "fused"
        assert client.bearer_token == "lease-id.secret"
        assert client.lease_policy == "experiment-a"

        with mock.patch("urllib.request.urlopen") as urlopen:
            response = urlopen.return_value.__enter__.return_value
            response.read.return_value = b"{}"
            client.generate(
                idempotency_key="request",
                policy="experiment-a",
                prompts=["hello"],
                max_tokens=1,
            )
            request = urlopen.call_args.args[0]
            assert request.get_header("Authorization") == "Bearer lease-id.secret"
            cohort = json.loads(request.data)["cohort"]
            assert cohort["id"].startswith("fork-")
            assert cohort["size"] == 2
            assert cohort["maxWaitMs"] == 250


def test_rollout_lease_environment_overrides_assignment():
    with tempfile.TemporaryDirectory() as directory:
        assignment = Path(directory) / "fork-env"
        assignment.write_text(
            "SMOLVM_ROLLOUT_URL=http://host/api/v1/rollout-executors/file\n"
            "SMOLVM_ROLLOUT_TOKEN=file-token\n"
            "SMOLVM_ROLLOUT_EXECUTOR=file\n"
            "SMOLVM_ROLLOUT_POLICY=file-policy\n",
            encoding="utf-8",
        )
        environment = {
            "SMOLVM_ROLLOUT_URL": "http://host/api/v1/rollout-executors/env",
            "SMOLVM_ROLLOUT_TOKEN": "env-token",
            "SMOLVM_ROLLOUT_EXECUTOR": "env",
            "SMOLVM_ROLLOUT_POLICY": "env-policy",
        }
        with mock.patch.dict(os.environ, environment, clear=True):
            client = RolloutClient(fork_env_path=assignment)
        assert client.executor == "env"
        assert client.bearer_token == "env-token"
        assert client.lease_policy == "env-policy"


def test_rollout_incomplete_lease_assignment_fails_closed():
    with tempfile.TemporaryDirectory() as directory:
        assignment = Path(directory) / "fork-env"
        assignment.write_text("SMOLVM_ROLLOUT_TOKEN=secret\n", encoding="utf-8")
        with mock.patch.dict(os.environ, {}, clear=True):
            try:
                RolloutClient(fork_env_path=assignment)
                raise AssertionError("should reject an incomplete assignment")
            except RuntimeError as error:
                assert "missing" in str(error)


def test_rollout_explicit_cohort_is_validated_and_encoded():
    client = RecordingRolloutClient()
    common = {
        "idempotency_key": "request-1",
        "policy": "policy-1",
        "prompts": ["hello"],
        "max_tokens": 8,
    }
    client.generate(
        **common,
        cohort_id="training-step-1",
        cohort_size=4,
        cohort_max_wait_ms=250,
    )
    assert client.recorded[2]["cohort"] == {
        "id": "training-step-1",
        "size": 4,
        "maxWaitMs": 250,
    }
    for invalid in (
        {"cohort_id": "training-step-1"},
        {"cohort_max_wait_ms": 250},
        {"cohort_id": "training-step-1", "cohort_size": 0},
    ):
        try:
            client.job(**common, **invalid)
            raise AssertionError("should reject an invalid cohort")
        except ValueError:
            pass


def test_rollout_automatic_cohorts_are_aligned_retry_stable_and_optional():
    environment = {
        "SMOLVM_FORK_BATCH_ID": "batch-1",
        "SMOLVM_FORK_BATCH_SIZE": "2",
    }
    common = {
        "policy": "policy-1",
        "prompts": ["hello"],
        "max_tokens": 8,
    }
    with mock.patch.dict(os.environ, environment, clear=True):
        first = RecordingRolloutClient()
        second = RecordingRolloutClient()
        first.generate(idempotency_key="learner-0-step-0", **common)
        second.generate(idempotency_key="learner-1-step-0", **common)
        first_cohort = first.recorded[2]["cohort"]
        assert first_cohort == second.recorded[2]["cohort"]
        assert first_cohort["size"] == 2
        assert first_cohort["maxWaitMs"] == 250

        first.generate(idempotency_key="learner-0-step-0", **common)
        assert first.recorded[2]["cohort"] == first_cohort
        first.generate(idempotency_key="learner-0-step-1", **common)
        second.generate(idempotency_key="learner-1-step-1", **common)
        assert first.recorded[2]["cohort"] == second.recorded[2]["cohort"]
        assert first.recorded[2]["cohort"] != first_cohort

        disabled = RecordingRolloutClient(auto_fork_cohort=False)
        disabled.generate(idempotency_key="uncoordinated", **common)
        assert "cohort" not in disabled.recorded[2]


def test_rollout_automatic_cohorts_partition_large_batches():
    common = {
        "policy": "policy-1",
        "prompts": ["hello"],
        "max_tokens": 8,
    }
    cohorts = []
    for index in (0, 255, 256, 299):
        environment = {
            "SMOLVM_FORK_BATCH_ID": "batch-large",
            "SMOLVM_FORK_BATCH_SIZE": "300",
            "SMOLVM_FORK_INDEX": str(index),
        }
        with mock.patch.dict(os.environ, environment, clear=True):
            client = RecordingRolloutClient()
            client.generate(idempotency_key=f"learner-{index}", **common)
            cohorts.append(client.recorded[2]["cohort"])
    assert cohorts[0] == cohorts[1]
    assert cohorts[0]["size"] == 256
    assert cohorts[2] == cohorts[3]
    assert cohorts[2]["size"] == 44
    assert cohorts[0]["id"] != cohorts[2]["id"]


# --- _native_config: a .smolmachine create honours the caller's egress (#1989) ---
# The native create reads `resources.network is False` as "egress off" and an
# allow list as replacing the pack's; saying nothing keeps the pack's policy.
def test_pack_without_caller_egress_says_nothing_about_the_network():
    res = _native_config("m", MachineConfig(image="app.smolmachine")).get("resources", {})
    assert res.get("network") is None
    assert "allowed_cidrs" not in res
    assert "allowed_hosts" not in res


def test_pack_create_forwards_the_callers_allow_list():
    cfg = MachineConfig(
        image="app.smolmachine",
        resources=ResourceSpec(allow_hosts=["api.github.com"], allow_cidrs=["10.0.0.0/8"]),
    )
    res = _native_config("m", cfg)["resources"]
    assert res["allowed_cidrs"] == ["10.0.0.0/8"]
    assert res["allowed_hosts"] == ["api.github.com"]


def test_pack_create_hands_network_false_to_the_native_create_over_an_allow_list():
    for cfg in (
        MachineConfig(image="app.smolmachine", network=False),
        MachineConfig(image="app.smolmachine", resources=ResourceSpec(network=False)),
        MachineConfig(
            image="app.smolmachine",
            resources=ResourceSpec(network=False, allow_hosts=["api.github.com"], allow_cidrs=["10.0.0.0/8"]),
        ),
    ):
        res = _native_config("m", cfg)["resources"]
        assert res["network"] is False
        assert "allowed_cidrs" not in res
        assert "allowed_hosts" not in res


def test_pack_create_empty_allow_list_allows_nothing():
    cfg = MachineConfig(image="app.smolmachine", resources=ResourceSpec(allow_hosts=[]))
    res = _native_config("m", cfg)["resources"]
    assert res["allowed_cidrs"] == ["127.0.0.0/8", "::1/128"]
    assert res["allowed_hosts"] == []


def test_pack_create_passes_the_override_to_the_native_engine():
    calls = []

    class FakeNativeMachine:
        @staticmethod
        def create_from_pack(*args):
            calls.append(args)
            raise RuntimeError("[INVALID_CONFIG] stop here")

    fake = SimpleNamespace(Machine=FakeNativeMachine)
    cfg = MachineConfig(
        name="p", image="/tmp/app.smolmachine",
        resources=ResourceSpec(allow_hosts=["api.github.com"]),
    )
    with mock.patch.object(transport_module, "_load_native", return_value=fake):
        try:
            transport_module.make_transport(cfg, ConnectOptions())
        except SmolError:
            pass
    assert len(calls) == 1
    assert calls[0][0] == "p"
    assert calls[0][1] == "/tmp/app.smolmachine"
    assert calls[0][2]["resources"]["allowed_hosts"] == ["api.github.com"]


def test_pack_create_passes_network_false_to_the_native_engine():
    calls = []

    class FakeNativeMachine:
        @staticmethod
        def create_from_pack(*args):
            calls.append(args)
            raise RuntimeError("[INVALID_CONFIG] stop here")

    fake = SimpleNamespace(Machine=FakeNativeMachine)
    cfg = MachineConfig(name="p", image="/tmp/app.smolmachine", network=False)
    with mock.patch.object(transport_module, "_load_native", return_value=fake):
        try:
            transport_module.make_transport(cfg, ConnectOptions())
        except SmolError:
            pass
    assert len(calls) == 1
    assert calls[0][2]["resources"]["network"] is False


# --- resolve_network: a top-level `network` must not be dropped (Node parity) ---
def test_toplevel_network_is_honoured_instead_of_dropped():
    cfg = MachineConfig(image="alpine", network=True)
    assert resolve_network(cfg) is True
    assert _native_config("m", cfg)["resources"]["network"] is True


def test_resources_network_still_wins_when_both_are_given():
    cfg = MachineConfig(image="alpine", network=True, resources=ResourceSpec(network=False))
    assert resolve_network(cfg) is False
    assert _native_config("m", cfg)["resources"]["network"] is False


def test_canonical_resources_network_is_unchanged():
    cfg = MachineConfig(image="alpine", resources=ResourceSpec(network=True))
    assert resolve_network(cfg) is True
    assert _native_config("m", cfg)["resources"]["network"] is True


def test_asking_for_neither_leaves_network_unset():
    cfg = MachineConfig(image="alpine")
    assert resolve_network(cfg) is None
    assert "resources" not in _native_config("m", cfg)


def test_toplevel_network_alone_still_emits_a_resources_block():
    # The whole point of the fix: no ResourceSpec at all, network asked for at
    # the top level, and the native config must still carry it.
    cfg = MachineConfig(image="alpine", network=True)
    native = _native_config("m", cfg)
    assert native["resources"] == {"network": True}


if __name__ == "__main__":
    import traceback

    fns = [v for k, v in sorted(globals().items()) if k.startswith("test_") and callable(v)]
    passed = failed = 0
    for fn in fns:
        try:
            fn()
            passed += 1
            print(f"  ok {fn.__name__}")
        except Exception:  # noqa: BLE001
            failed += 1
            print(f"  FAIL {fn.__name__}")
            traceback.print_exc()
    print(f"\n{passed} passed, {failed} failed")
    sys.exit(1 if failed else 0)
