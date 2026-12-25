#!/usr/bin/env bash
# Controllable /usage JSON stub for Tracks B & C (zero network).
# Set MOCK_REMAINING (default: 0.80; e.g. 0.04 for Red) and optionally MOCK_RESET_TIME.
set -euo pipefail

REMAINING="${MOCK_REMAINING:-${MOCK_QUOTA_REMAINING:-0.80}}"
WEEKLY_REMAINING="${MOCK_WEEKLY_REMAINING:-0.80}"
RESET_TIME="${MOCK_RESET_TIME:-2027-01-15T18:00:00Z}"

cat <<EOF
{
  "status": "SUCCESS",
  "command": {
    "name": "usage",
    "data": {
      "groups": [
        {
          "name": "Gemini Models",
          "description": "Gemini 4 family",
          "buckets": [
            {
              "id": "gemini-5h",
              "name": "5-hour window",
              "window": "5h",
              "remaining_fraction": ${REMAINING},
              "reset_time": "${RESET_TIME}"
            },
            {
              "id": "gemini-weekly",
              "name": "Weekly window",
              "window": "weekly",
              "remaining_fraction": ${WEEKLY_REMAINING},
              "reset_time": "${RESET_TIME}"
            }
          ]
        },
        {
          "name": "Claude and GPT models",
          "description": "Third-party models",
          "buckets": [
            {
              "id": "third-party-5h",
              "name": "5-hour window",
              "window": "5h",
              "remaining_fraction": ${REMAINING},
              "reset_time": "${RESET_TIME}"
            },
            {
              "id": "third-party-weekly",
              "name": "Weekly window",
              "window": "weekly",
              "remaining_fraction": ${WEEKLY_REMAINING},
              "reset_time": "${RESET_TIME}"
            }
          ]
        }
      ]
    }
  }
}
EOF
