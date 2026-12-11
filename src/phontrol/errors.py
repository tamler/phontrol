from __future__ import annotations

EXIT_OK = 0
EXIT_ERROR = 1
EXIT_USAGE = 2
EXIT_TIMEOUT = 3
EXIT_DEVICE = 4


class PhontrolError(Exception):
    """Base error with machine-readable code and process exit code."""

    def __init__(self, code: str, message: str, exit_code: int = EXIT_ERROR) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.exit_code = exit_code


class ValidationError(PhontrolError):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(code=code, message=message, exit_code=EXIT_USAGE)


class StaleRefError(PhontrolError):
    def __init__(self, message: str) -> None:
        super().__init__(code="stale_ref", message=message, exit_code=EXIT_USAGE)


class DeviceError(PhontrolError):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(code=code, message=message, exit_code=EXIT_DEVICE)


class WaitTimeoutError(PhontrolError):
    def __init__(self, message: str, last_state: dict[str, object] | None = None) -> None:
        super().__init__(code="timeout", message=message, exit_code=EXIT_TIMEOUT)
        self.last_state = last_state or {}
