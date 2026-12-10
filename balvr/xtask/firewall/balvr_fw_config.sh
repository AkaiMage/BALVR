#!/usr/bin/env bash
# Basic script to add / remove firewall configuration for BALVR
# Usage: ./balvr_fw_config.sh add|remove
# Exit codes:
# 1 - Invalid command
# 2 - Invalid action
# 3 - Failed to copy UFW configuration
# 99 - Firewall not found
# 126 - pkexec failed - Request dismissed

firewalld_cfg() {
    local script_dir
    script_dir="$(dirname "$(realpath "${0}")")"
    if [ "${1}" == 'add' ]; then
        if [ -f "${script_dir}/balvr-firewalld.xml" ]; then
            mkdir -p /etc/firewalld/services
            cp "${script_dir}/balvr-firewalld.xml" /etc/firewalld/services/balvr.xml
            firewall-cmd --reload >/dev/null 2>&1 || true
        elif [ -f '/usr/share/balvr/balvr-firewalld.xml' ]; then
            mkdir -p /etc/firewalld/services
            cp '/usr/share/balvr/balvr-firewalld.xml' /etc/firewalld/services/balvr.xml
            firewall-cmd --reload >/dev/null 2>&1 || true
        fi
    fi

    # Iterate around each active zone
    for zone in $(firewall-cmd --get-active-zones | grep -P --only-matching '^[\w/-]+'); do
        if [ "${1}" == 'add' ]; then
            # If running or permanent balvr service is missing, add it
            if ! firewall-cmd --zone="${zone}" --list-services | grep 'balvr' >/dev/null 2>&1; then
                firewall-cmd --zone="${zone}" --add-service='balvr'
            fi
            if ! firewall-cmd --zone="${zone}" --list-services --permanent | grep 'balvr' >/dev/null 2>&1; then
                firewall-cmd --zone="${zone}" --add-service='balvr' --permanent
            fi
        elif [ "${1}" == 'remove' ]; then
            # If running or persistent balvr service exists, remove it
            if firewall-cmd --zone="${zone}" --list-services | grep 'balvr' >/dev/null 2>&1; then
                firewall-cmd --zone="${zone}" --remove-service='balvr'
            fi
            if firewall-cmd --zone="${zone}" --list-services --permanent | grep 'balvr' >/dev/null 2>&1; then
                firewall-cmd --zone="${zone}" --remove-service='balvr' --permanent
            fi
        else
            exit 2
        fi
    done
}

ufw_cfg() {
    # Try and install the application file
    if ! ufw app info 'balvr'; then
        # Pull application file from local build first if the script lives inside it
        if [ -f "$(dirname "$(realpath "${0}")")/ufw-balvr" ]; then
            cp "$(dirname "$(realpath "${0}")")/ufw-balvr" '/etc/ufw/applications.d/'
        elif [ -f '/usr/share/balvr/ufw-balvr' ]; then
            cp '/usr/share/balvr/ufw-balvr' '/etc/ufw/applications.d/'
        else
            exit 3
        fi
    fi

    if [ "${1}" == 'add' ] && ! ufw status | grep 'balvr' >/dev/null 2>&1; then
        ufw allow 'balvr'
    elif [ "${1}" == 'remove' ] && ufw status | grep 'balvr' >/dev/null 2>&1; then
        ufw delete allow 'balvr'
    else
        exit 2
    fi
}

iptables_cfg() {
    first_port_match_count=$(iptables -S | grep -c '9943')
    second_port_match_count=$(iptables -S | grep -c '9944')
    third_port_match_count=$(iptables -S | grep -c '9945')
    if [ "${1}" == 'add' ]; then
        if [ "$first_port_match_count" == "0" ] || [ "$second_port_match_count" == "0" ] || [ "$third_port_match_count" == "0" ]; then
            if [ ! -d '/etc/iptables' ]; then
                mkdir '/etc/iptables'
            fi

            for port in 9943 9944 9945; do
                iptables -C OUTPUT -p tcp --sport "$port" -j ACCEPT 2>/dev/null || iptables -I OUTPUT -p tcp --sport "$port" -j ACCEPT
                iptables -C INPUT -p tcp --dport "$port" -j ACCEPT 2>/dev/null || iptables -I INPUT -p tcp --dport "$port" -j ACCEPT
                iptables -C OUTPUT -p udp --sport "$port" -j ACCEPT 2>/dev/null || iptables -I OUTPUT -p udp --sport "$port" -j ACCEPT
                iptables -C INPUT -p udp --dport "$port" -j ACCEPT 2>/dev/null || iptables -I INPUT -p udp --dport "$port" -j ACCEPT
            done
            iptables-save >/etc/iptables/rules.v4
        fi
    elif [ "${1}" == 'remove' ]; then
        if [ "$first_port_match_count" != "0" ] || [ "$second_port_match_count" != "0" ] || [ "$third_port_match_count" != "0" ]; then
            for port in 9943 9944 9945; do
                iptables -D OUTPUT -p tcp --sport "$port" -j ACCEPT 2>/dev/null || true
                iptables -D INPUT -p tcp --dport "$port" -j ACCEPT 2>/dev/null || true
                iptables -D OUTPUT -p udp --sport "$port" -j ACCEPT 2>/dev/null || true
                iptables -D INPUT -p udp --dport "$port" -j ACCEPT 2>/dev/null || true
            done
            iptables-save >/etc/iptables/rules.v4
        fi
    else
        exit 2
    fi
}

main() {
    # If we're not root use pkexec for GUI prompt
    if [ "${USER}" == 'root' ]; then
        # Check if firewall-cmd exists and firewalld is running
        if which firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
            firewalld_cfg "${1,,}"
        # Check if ufw exists and is running
        elif which ufw >/dev/null 2>&1 && ! ufw status | grep 'Status: inactive' >/dev/null 2>&1; then
            ufw_cfg "${1,,}"
        elif which iptables >/dev/null 2>&1; then
            iptables_cfg "${1,,}"
        else
            exit 99
        fi
    else
        pkexec "$(realpath "${0}")" "${@}"
    fi
}

main "${@}"
