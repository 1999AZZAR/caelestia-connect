import runpy
import sys

if sys.argv[1:] == ["--presenter"]:
    # The daemon feeds the presentation pointer overlay through stdin.
    sys.argv = sys.argv[:1]
    runpy.run_module("caelestia_connect.ui.presenter", run_name="__main__")
    sys.exit(0)

from .app import main

sys.exit(main())
