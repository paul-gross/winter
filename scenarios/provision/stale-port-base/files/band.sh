#!/bin/sh
line="band env=${WINTER_ENV-unset} BAND_KEY=${BAND_KEY-unset} WINTER_PORT_BASE=${WINTER_PORT_BASE-unset}"
echo "$line"
printf '%s\n' "$line" >> "$WINTER_WORKSPACE_DIR/handler.log"
