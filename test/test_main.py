import logging

from src.__main__ import _log_system_message


def test_no_active_stream_logged_as_info(caplog):
    with caplog.at_level(logging.INFO):
        _log_system_message(
            "[youtube] failed to open chat: no active stream "
            "(channel may be offline), retrying in 60s"
        )

    assert caplog.records[-1].levelno == logging.INFO


def test_bootstrap_parse_failure_logged_as_info(caplog):
    with caplog.at_level(logging.INFO):
        _log_system_message(
            "[youtube] Unable to parse initial video data, retrying in 60s"
        )

    assert caplog.records[-1].levelno == logging.INFO


def test_other_system_message_logged_as_warning(caplog):
    with caplog.at_level(logging.INFO):
        _log_system_message("[youtube] failed to open chat: HTTP 403")

    assert caplog.records[-1].levelno == logging.WARNING
