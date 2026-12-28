#!/bin/sh
# Write ~ instead of the home folder into what is built, so that the app does
# not show the name of the user who built it.
exec "$@" --remap-path-prefix "$HOME=~"
