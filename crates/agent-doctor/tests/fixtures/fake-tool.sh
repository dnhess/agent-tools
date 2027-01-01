#!/bin/sh
# Stands in for every external tool agent-doctor runs. A test links this file as
# <sandbox>/bin/<tool> and scripts each call in <sandbox>/replies/<tool and args>.
# It is checked in, never written by a test, so Linux cannot report "text file busy".
reply="${0%/*}/../replies/${0##*/} $*"
if [ -f "$reply" ]; then
    . "$reply"
else
    echo "no scripted reply for: ${0##*/} $*" >&2
    exit 127
fi
