# Password-protected test archives

Made with real tools, never by our own code, so the tests prove we read what other programs write.
All use the password `secret` unless noted. The plain files they hold:

- `hello.txt`: `hello, protected world\n`
- `empty.txt`: empty
- `stored.bin`: bytes `(i * 7) % 251` for `i` in `0..5000`
- `big.txt`: lines `line {i} of the big file\n` for `i` in `0..3000`
- `sub/inner.txt`: `inside a folder\n`

| File | Made with |
| --- | --- |
| `zipcrypto.zip` | Info-ZIP `zip -r -P secret`, then `zip -0 -P secret` for `stored.bin` (hello, empty, inner, stored are stored; `big.txt` is deflated) |
| `streamed.zip` | `cat hello.txt \| zip -P secret - ` (one entry named `-`, with a data descriptor) |
| `aes128.zip`, `aes192.zip`, `aes256.zip` | `7z a -tzip -psecret -mem=AES128/192/256` with all the files above |
| `aes256store.zip` | `7z a -tzip -psecret -mem=AES256 -mx=0` with `hello.txt` and `stored.bin` |
| `unicode_zipcrypto.zip` | Info-ZIP `zip -P pässwörd` (UTF-8 bytes), one file `uni.txt` (`unicode ok\n`). 7-Zip refuses non-ASCII zip passwords, so there is no AES one. |
