#!/bin/sh
set -eu

directory=${MUNI_SEARCH_MODEL:-data/models/bge-small-en-v1.5}
release=5c38ec7c405ec4b44b94cc5a9bb96e735b38267a
base="https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/$release"

mkdir -p "$directory"
temporary=$(mktemp -d "$directory/.download.XXXXXXXX")
trap 'rm -f "$temporary/model.safetensors" "$temporary/vocab.txt"; rmdir "$temporary"' EXIT
trap 'exit 1' HUP INT TERM

digest() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum < "$1" | cut -d ' ' -f 1
    else
        shasum -a 256 < "$1" | cut -d ' ' -f 1
    fi
}

install_file() {
    name=$1
    expected=$2
    if [ -f "$directory/$name" ] && [ "$(digest "$directory/$name")" = "$expected" ]; then
        return
    fi
    curl --fail --silent --show-error --location --retry 2 \
        --output "$temporary/$name" "$base/$name?download=true"
    if [ "$(digest "$temporary/$name")" != "$expected" ]; then
        printf 'BGE checksum verification failed for %s\n' "$name" >&2
        exit 1
    fi
    mv -f "$temporary/$name" "$directory/$name"
}

install_file vocab.txt 07eced375cec144d27c900241f3e339478dec958f92fddbc551f295c992038a3
install_file model.safetensors 3c9f31665447c8911517620762200d2245a2518d6e7208acc78cd9db317e21ad
printf 'BGE-small-en-v1.5 is ready in %s\n' "$directory"
