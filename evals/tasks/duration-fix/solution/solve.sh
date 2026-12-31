#!/bin/sh
set -eu
sed -i 's/hours % 24/hours/' duration.py
