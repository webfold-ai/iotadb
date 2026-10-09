#!/bin/bash
set -eu
cd /home/user-admin/factory/embed-plane
cargo check --quiet 2>&1 | tail -50
