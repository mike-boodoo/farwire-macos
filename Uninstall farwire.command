#!/bin/bash
# Double-click in Finder to remove farwire from your plug-in folders.
cd "$(dirname "$0")" || exit 1
./install-macos.sh --uninstall
status=$?
echo
read -r -p "Press Return to close this window. " _
exit $status
