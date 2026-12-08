set windows-shell := ["powershell.exe", "-NoLogo", "-NonInteractive", "-Command"]

python := env_var_or_default("SIDECARKIT_TEST_PYTHON", "python")

python-wheel:
    vx uv build --wheel --python "{{python}}" --out-dir dist

python-sdist:
    vx uv build --sdist --python "{{python}}" --out-dir dist

python-test:
    vx uv run --no-project --python "{{python}}" python -m unittest discover -s python/tests -v

python-wheel-check wheel:
    vx uv run --no-project --python "{{python}}" python scripts/check_python_wheel.py "{{wheel}}"

rust-check:
    vx cargo test -p sidecarkit --all-targets --all-features
    vx cargo test -p sidecarkit-ffi --all-targets

audit:
    vx cargo generate-lockfile
    vx cargo audit --deny warnings
