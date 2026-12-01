"""Exercise a host directory through the installed Windows wheel."""
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

from smol import ConnectOptions, Machine, MachineConfig, MountSpec, local_availability


def main():
    available, code, reason = local_availability()
    if not available:
        if ("--allow-no-whp" in sys.argv and code == "HYPERVISOR_UNAVAILABLE"
                and "Windows Hypervisor Platform" in reason):
            print(reason)
            return
        raise RuntimeError(f"{code}: {reason}")

    with TemporaryDirectory(prefix="smol sdk ") as directory:
        project = Path(directory)
        (project / "input").write_bytes(b"from host")
        config = MachineConfig(mounts=[MountSpec(source=directory, target="/project")])
        with Machine.create(config, ConnectOptions(target="local")) as vm:
            result = vm.exec(["sh", "-c", "cat /project/input && printf guest > /project/output"])
            assert result.assert_success().stdout == "from host"
            assert (project / "output").read_bytes() == b"guest"


if __name__ == "__main__":
    main()
