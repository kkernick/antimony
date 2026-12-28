#!/bin/sh
set -eu

getent passwd antimony >/dev/null 2>&1 || useradd -r antimony
getent passwd antimony-lockdown >/dev/null 2>&1 || useradd -r antimony-lockdown

# Clear the cache to prevent erroneously taking ownership of links.
rm -rf /usr/share/antimony/cache
chown antimony:antimony -R /usr/share/antimony
chown antimony:antimony /usr/bin/antimony

mkdir -p /usr/share/antimony/lockdown
chown antimony-lockdown:antimony-lockdown -R /usr/share/antimony/lockdown
chown antimony-lockdown:antimony-lockdown /usr/share/antimony/utilities/antimony-lockdown

chmod ug+s /usr/bin/antimony
chmod ug+s /usr/share/antimony/utilities/antimony-lockdown
setcap cap_sys_ptrace+ep /usr/share/antimony/utilities/antimony-dumper
setcap cap_sys_ptrace,cap_audit_read+ep /usr/share/antimony/utilities/antimony-monitor
setcap cap_fowner+ep /usr/share/antimony/utilities/antimony-writer

if [ -f /usr/bin/aa-status ] && [ -f /usr/bin/systemctl ]; then
    systemctl reload apparmor || true
fi
