"""
Execution wrapper for python -m kurogane.
"""

import sys
from .cli import _silence_broken_pipe, main

if __name__ == "__main__":
    try:
        rc = main()
    except BrokenPipeError:
        _silence_broken_pipe()
        rc = 0
    sys.exit(rc)
