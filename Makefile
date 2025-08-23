.PHONY: build run

build:
	uv pip install -r requirements.txt
	maturin develop --release

run:
	python script.py $(filename)
