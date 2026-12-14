#!/bin/sh
# Stands in for the browser (AR_TEST_BROWSER): opens the sign-in URL and follows the redirects to the app's loopback.
exec curl --silent --location --output /dev/null "$1"
