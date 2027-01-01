"""Every VM of a function wakes up from the same saved memory, also with the same state of `random`
and of OpenSSL. fire sends SIGURG to a VM that woke up, and this gives them fresh seeds. Programs
ignore that signal unless they ask for it. `secrets`, `uuid4` and `os.urandom` don't need this."""
import sys


def reseed(*_):
    import os

    random = sys.modules.get("random")
    if random:
        random.seed()
    numpy = sys.modules.get("numpy.random")
    if numpy:
        numpy.seed()
    ssl = sys.modules.get("_ssl")
    if ssl:
        ssl.RAND_add(os.urandom(32), 32.0)


try:
    import signal

    signal.signal(signal.SIGURG, reseed)
except (ImportError, ValueError, AttributeError):
    pass
