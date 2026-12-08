set windows-shell := ["powershell.exe", "-NoLogo", "-NonInteractive", "-Command"]

python := env_var_or_default("SIDECARKIT_TEST_PYTHON", "python")

python-wheel:
    vx uvx maturin build --release --out dist --interpreter "{{python}}"

python-test:
    vx uv run --no-project --python "{{python}}" python -m unittest discover -s python/tests -v

python-wheel-check wheel:
    vx uv run --no-project --python "{{python}}" python scripts/check_python_wheel.py "{{wheel}}"

rust-check:
    vx cargo test -p sidecarkit --all-targets --all-features
