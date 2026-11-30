from unittest import mock

from planoai import docker_cli

INTERNAL_EGRESS_PORT = 12001


def _published_ports(gateway_ports):
    with mock.patch.object(
        docker_cli, "_prepare_docker_config", return_value="/tmp/plano_config.yaml"
    ), mock.patch.object(docker_cli.subprocess, "run") as run:
        run.return_value = mock.Mock(returncode=0, stdout="", stderr="")
        docker_cli.docker_start_plano_detached(
            "/tmp/plano_config.yaml", {}, gateway_ports
        )

    args = run.call_args.args[0]
    return [args[i + 1] for i, arg in enumerate(args) if arg == "-p"]


def test_internal_egress_port_is_not_published():
    published = _published_ports([12000, 10000])

    for mapping in published:
        host_port, container_port = mapping.split(":")
        assert int(host_port) != INTERNAL_EGRESS_PORT
        assert int(container_port) != INTERNAL_EGRESS_PORT


def test_gateway_ports_and_admin_port_are_published():
    published = _published_ports([12000, 8001])

    assert "12000:12000" in published
    assert "8001:8001" in published
    assert "19901:9901" in published
