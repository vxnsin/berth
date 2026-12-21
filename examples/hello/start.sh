#!/bin/sh
mkdir -p /www
echo "<p>$GREETING</p>" > /www/index.html
exec httpd -f -p 8080 -h /www
