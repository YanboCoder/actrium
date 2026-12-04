#!/usr/bin/env bash
#
# readiness.sh — poll loran actr_registry until a service registers.
# Language-agnostic (pure sqlite). Shared by the Kotlin e2e suites.
# Sourced alongside package-runtime-echo/lib/common.sh.

wait_for_service_registration() {
    local db_path="$1"
    local realm="$2"
    local publisher="$3"
    local actr_name="$4"
    local timeout_seconds="${5:-60}"
    local poll_interval="${SERVICE_READY_POLL_INTERVAL_SECONDS:-1}"
    local deadline=$((SECONDS + timeout_seconds))

    if [[ ! "$realm" =~ ^[a-z0-9.@-]+$ ]]; then
        echo "Invalid realm: $realm" >&2
        return 2
    fi
    if [[ ! "$publisher" =~ ^[A-Za-z0-9_.-]+$ ]] || [[ ! "$actr_name" =~ ^[A-Za-z0-9_.-]+$ ]]; then
        echo "Invalid actr type: ${publisher}:${actr_name}" >&2
        return 2
    fi

    while [ "$SECONDS" -lt "$deadline" ]; do
        if [ -f "$db_path" ]; then
            local service_count
            service_count="$(
                sqlite3 "$db_path" "
                    SELECT COUNT(*)
                    FROM actr_registry
                    WHERE actr_realm = '${realm}'
                      AND actr_publisher = '${publisher}'
                      AND actr_device_name = '${actr_name}'
                      AND service_name = '${publisher}:${actr_name}'
                      AND status = 'Available';
                " 2>/dev/null || true
            )"
            if [[ "$service_count" =~ ^[0-9]+$ ]] && [ "$service_count" -gt 0 ]; then
                return 0
            fi
        fi

        sleep "$poll_interval"
    done

    return 1
}
