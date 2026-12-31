# One HTTP request on the standard input: the answer is its method.
read -r method _
while read -r line; do
  [ "${#line}" -le 1 ] && break
done
printf 'HTTP/1.1 200 OK\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "${#method}" "$method"
