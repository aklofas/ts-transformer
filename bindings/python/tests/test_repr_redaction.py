"""Secrets in URLs and stream IDs never reach `repr()` or error text."""

from __future__ import annotations

import ipaddress

import pytest

import tstrans.hls as hls
import tstrans.rist as rist
import tstrans.rtp as rtp
import tstrans.srt as srt
import tstrans.tcp as tcp
import tstrans.udp as udp
from tstrans.shells import Sender

SECRET = "hunter2"


def _clean(text: str, host_port: str) -> None:
    assert SECRET not in text, text
    assert host_port in text, text
    assert "<redacted>" in text, text


def test_rist_transport_builder_repr():
    url = f"rist://user:{SECRET}@10.0.0.5:5000?secret={SECRET}"
    _clean(repr(rist.Transport.builder().url(url)), "10.0.0.5:5000")


def test_rist_recv_transport_builder_repr():
    url = f"rist://@0.0.0.0:5000?secret={SECRET}"
    _clean(repr(rist.RecvTransport.builder().bind_url(url)), "0.0.0.0:5000")


def test_srt_builder_repr():
    url = f"srt://10.0.0.5:9000?passphrase={SECRET}"
    _clean(repr(srt.Builder(url)), "10.0.0.5:9000")


@pytest.mark.parametrize("key", ["streamid", "srt_streamid"])
def test_srt_builder_repr_hides_stream_id(key):
    url = f"srt://10.0.0.5:9000?{key}={SECRET}"
    _clean(repr(srt.Builder(url)), "10.0.0.5:9000")


def test_rtsp_client_config_repr_password_with_question_mark():
    url = f"rtsp://cam:{SECRET}?x@10.0.0.5:554/s"
    _clean(repr(rtp.RtspClientConfig(url)), "10.0.0.5:554")


def test_rtsp_client_config_repr():
    url = f"rtsp://cam:{SECRET}@10.0.0.5:554/s"
    _clean(repr(rtp.RtspClientConfig(url)), "10.0.0.5:554")


def test_tcp_transport_builder_repr():
    url = f"tcp://u:{SECRET}@10.0.0.5:7000"
    _clean(repr(tcp.Transport.builder().url(url)), "10.0.0.5:7000")


def test_the_reprs_show_the_addresses_to_dial_and_no_password():
    addrs = [ipaddress.ip_address("10.0.0.5"), ipaddress.ip_address("2001:db8::5")]
    shown = 'connect_to=["10.0.0.5", "2001:db8::5"]'
    builder = tcp.Transport.builder().url(f"tcp://u:{SECRET}@relay.example:7000").connect_to(addrs)
    config = rtp.RtspClientConfig(f"rtsp://cam:{SECRET}@cam.example:554/s", connect_to=addrs)
    for text, host_port in ((repr(builder), "relay.example:7000"), (repr(config), "cam.example:554")):
        _clean(text, host_port)
        assert shown in text, text
    assert "connect_to=None" in repr(tcp.Transport.builder())


def test_udp_transport_builder_repr():
    url = f"udp://u:{SECRET}@10.0.0.5:7000"
    _clean(repr(udp.Transport.builder().url(url)), "10.0.0.5:7000")


def test_udp_recv_transport_builder_repr():
    url = f"udp://u:{SECRET}@0.0.0.0:7000"
    _clean(repr(udp.RecvTransport.builder().bind_url(url)), "0.0.0.0:7000")


def test_unsupported_scheme_error_text():
    url = f"nope://u:{SECRET}@10.0.0.5:1?token={SECRET}"
    with pytest.raises(ValueError) as exc:
        Sender.open(url)
    _clean(str(exc.value), "10.0.0.5:1")


def test_access_control_repr_hides_values():
    ac = srt.AccessControl.parse(f"#!::u=admin,r={SECRET}")
    text = repr(ac)
    assert SECRET not in text and "admin" not in text, text
    assert '"u"' in text and '"r"' in text, text
    assert text.count("<redacted>") == 2, text


def test_hls_builder_bind_error_text():
    with pytest.raises(ValueError) as exc:
        hls.HlsPublisherBuilder().bind(f"u:{SECRET}@10.0.0.5")
    _clean(str(exc.value), "10.0.0.5")


def test_hls_builder_from_url_error_text():
    with pytest.raises(Exception) as exc:
        hls.HlsPublisherBuilder().from_url(f"hls://u:{SECRET}@10.0.0.5:x/p")
    assert SECRET not in str(exc.value), str(exc.value)


@pytest.mark.parametrize("password", ["hun'ter2", "hun ter2", 'hun"ter2'])
def test_rtsp_client_config_repr_password_with_quote_or_space(password):
    url = f"rtsp://cam:{password}@10.0.0.5:554/s"
    text = repr(rtp.RtspClientConfig(url))
    assert "ter2" not in text, text
    assert "10.0.0.5:554" in text, text


def test_rtsp_client_config_repr_names_the_servers_keys_and_shows_no_value():
    """A key that is not the client's goes to the server and may hold a
    token under any name: the repr shows its name and no value, nor a part
    without `=`; the client's own keys say how it connects and stay."""
    url = (
        f"rtsp://admin:{SECRET}@10.0.0.5:554/live"
        "?token=T0KEN-A&authToken=T0KEN-B&channel=CHAN-C&transport=tcp&b4re-token"
    )
    text = repr(rtp.RtspClientConfig(url))
    for hidden in (SECRET, "T0KEN-A", "T0KEN-B", "CHAN-C", "b4re-token"):
        assert hidden not in text, text
    shown = (
        "rtsp://admin:<redacted>@10.0.0.5:554/live"
        "?token=<redacted>&authToken=<redacted>&channel=<redacted>&transport=tcp&<redacted>"
    )
    assert shown in text, text


def test_srt_builder_repr_passphrase_value_with_quote():
    text = repr(srt.Builder("srt://10.0.0.5:9000?passphrase=prefix'hunter2"))
    assert "hunter2" not in text, text
    assert "10.0.0.5:9000" in text, text


def test_hls_from_url_error_never_echoes_the_malformed_host():
    with pytest.raises(Exception) as exc:
        hls.HlsPublisherBuilder().from_url(f"hls://u:{SECRET}:8080/ss@10.0.0.5:8888/p")
    assert SECRET not in str(exc.value), str(exc.value)


def test_tcp_listener_builder_repr():
    url = f"tcps://u:{SECRET}@127.0.0.1:7000"
    _clean(repr(tcp.Listener.builder().bind(url)), "127.0.0.1:7000")


def test_rtsp_server_config_repr_hides_a_bind_url_secret():
    cfg = rtp.RtspServerConfig(
        bind_addr=f"rtsp://admin:{SECRET}@127.0.0.1:8554?token={SECRET}"
    )
    text = repr(cfg)
    _clean(text, "127.0.0.1:8554")
    assert text.startswith("RtspServerConfig(bind_addr="), text
    assert "max_sessions=100" in text, text


def test_rtsp_server_config_repr_keeps_a_plain_bind_address():
    assert "bind_addr='0.0.0.0:8554'" in repr(rtp.RtspServerConfig())
