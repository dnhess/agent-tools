#!/bin/sh
# Stands in for a real agent. Tests link it as <bin>/claude and script it with FAKE_AGENT.
# It is checked in, never written by a test, so Linux cannot report "text file busy".
eval "$FAKE_AGENT"
