# Looks at the image in the VM of a service, for `sh -c`, before a file of the check is there. The
# check sets:
#   state     the folder of the check in the VM
#   config    what the image says of its command
# It prints the program that the copy misses, or an empty line, and then the config.
#
# The VM has an empty `/run` and `/tmp` over the ones of the image, and a server can need a folder
# of these (`/run/mysqld`). A bind of the root has no other mount in it: there they are.
missing=
root=$state/image
if mkdir -p "$root" 2> /dev/null && mount --bind / "$root" 2> /dev/null; then
  for folder in run tmp; do
    [ -d "$root/$folder" ] || continue
    cp -a "$root/$folder/." "/$folder/" 2> /dev/null || missing=cp
  done
  umount "$root" 2> /dev/null
else
  missing=mount
fi
echo "$missing"
cat "$config"
