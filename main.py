"""Main entry point for UziClaw Telegram Bot."""

import logging
import os
import sys
from pathlib import Path

# Add project root to sys.path
PROJECT_ROOT = Path(__file__).resolve().parent
if str(PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(PROJECT_ROOT))

from src.config import TELEGRAM_TOKEN, MESH_TOKEN, ENABLE_TRAY_ICON
from src.session_manager import session_manager
from src.tray import start_tray_in_background, stop_tray
from logging.handlers import RotatingFileHandler
from src.bot import create_application


class SecretRedactingFormatter(logging.Formatter):
    """Log formatter that scrubs configured secrets from formatted log lines and tracebacks."""

    def __init__(self, fmt: str, datefmt: str | None = None, secrets: tuple[str, ...] = ()):
        super().__init__(fmt=fmt, datefmt=datefmt)
        self._secrets = tuple(s for s in secrets if s)

    def format(self, record: logging.LogRecord) -> str:
        rendered = super().format(record)
        for secret in self._secrets:
            if secret in rendered:
                rendered = rendered.replace(secret, "[REDACTED]")
        return rendered


def setup_logging() -> None:
    """Configure console and rotating file logging with secret redaction."""
    log_format = "%(asctime)s [%(levelname)s] %(name)s: %(message)s"
    formatter = SecretRedactingFormatter(
        log_format,
        datefmt="%Y-%m-%d %H:%M:%S",
        secrets=(TELEGRAM_TOKEN, MESH_TOKEN),
    )
    handlers: list[logging.Handler] = [
        RotatingFileHandler(
            PROJECT_ROOT / "bot.log",
            maxBytes=5 * 1024 * 1024,
            backupCount=3,
            encoding="utf-8",
        ),
    ]
    # Under pythonw.exe on Windows, sys.stderr is None; attaching StreamHandler would raise
    # and swallow an AttributeError inside StreamHandler.handleError() on every log record.
    if sys.stderr is not None:
        handlers.insert(0, logging.StreamHandler())
    for handler in handlers:
        handler.setFormatter(formatter)

    logging.basicConfig(
        level=logging.INFO,
        handlers=handlers,
    )
    # Prevent per-poll Telegram Bot API URLs (containing TELEGRAM_TOKEN) from flooding logs
    logging.getLogger("httpx").setLevel(logging.WARNING)
    logging.getLogger("httpcore").setLevel(logging.WARNING)


def main() -> None:
    """Run the bot."""
    try:
        os.chdir(PROJECT_ROOT)
    except OSError:
        pass
    setup_logging()
    logger = logging.getLogger("main")

    if not TELEGRAM_TOKEN or TELEGRAM_TOKEN == "your_telegram_bot_token_here":
        err_msg = (
            f"TELEGRAM_TOKEN is not configured!\n\n"
            f"Please create:\n{PROJECT_ROOT / '.env'}\n\n"
            f"and set your Telegram Bot token from @BotFather before starting."
        )
        logger.error(err_msg)
        if sys.platform == "win32":
            try:
                import ctypes
                ctypes.windll.user32.MessageBoxW(0, err_msg, "UziClaw Telegram Bridge", 0x10 | 0x0)
            except Exception:
                pass
        sys.exit(1)

    pid_file = PROJECT_ROOT / "data" / "uziclaw.pid"
    try:
        pid_file.parent.mkdir(parents=True, exist_ok=True)
        pid_file.write_text(str(os.getpid()), encoding="utf-8")
    except Exception as e:
        logger.debug("Could not write PID file %s: %s", pid_file, e)

    # Initialize desktop system tray icon if enabled
    if ENABLE_TRAY_ICON and "--no-tray" not in sys.argv:
        start_tray_in_background(session_manager=session_manager)

    logger.info("Starting UziClaw Telegram Bot...")
    try:
        app = create_application()
        app.run_polling(bootstrap_retries=-1)
    except (KeyboardInterrupt, SystemExit):
        logger.info("Shutdown requested. Stopping bot...")
    finally:
        stop_tray()
        try:
            if pid_file.exists() and pid_file.read_text(encoding="utf-8").strip() == str(os.getpid()):
                pid_file.unlink()
        except Exception:
            pass


if __name__ == "__main__":
    main()
