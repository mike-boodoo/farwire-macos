#!/bin/bash
# Double-click in Finder to install the latest farwire release into your DAW's plug-in folders.
# The first time, macOS may refuse to open it: right-click it, choose Open, then Open again.
cd "$(dirname "$0")" || exit 1
./install-macos.sh "$@"
status=$?
echo
read -r -p "Press Return to close this window. " _
exit $status
