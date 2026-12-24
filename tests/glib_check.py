"""Independent GLib validation of synthetic output. Print no input or keys."""
import ctypes as c
import sys

lib = c.CDLL("libglib-2.0.so.0")
ptr, string = c.c_void_p, c.c_char_p
lib.g_key_file_new.restype = ptr
lib.g_key_file_load_from_data.argtypes = (ptr, string, c.c_size_t, c.c_int, ptr)
lib.g_key_file_get_string.argtypes = (ptr, string, string, ptr)
lib.g_key_file_get_string.restype = string
lib.g_key_file_get_integer.argtypes = (ptr, string, string, ptr)
lib.g_key_file_get_uint64.argtypes = (ptr, string, string, ptr)
lib.g_key_file_get_uint64.restype = c.c_uint64
lib.g_key_file_free.argtypes = (ptr,)
f = lib.g_key_file_new()
data = sys.stdin.buffer.read()
assert lib.g_key_file_load_from_data(f, data, len(data), 0, None)
for group in (b'LinkKey', b'LongTermKey', b'LocalSignatureKey', b'RemoteSignatureKey'):
    key = lib.g_key_file_get_string(f, group, b'Key', None)
    assert key == bytes(range(16)).hex().upper().encode()
assert lib.g_key_file_get_integer(f, b'LongTermKey', b'EDiv', None) == 4660
assert lib.g_key_file_get_uint64(f, b'LongTermKey', b'Rand', None) == 72623859790382856
assert lib.g_key_file_get_integer(f, b'RemoteSignatureKey', b'Counter', None) == 5678
assert lib.g_key_file_get_string(f, b'General', b'Alias', None) == b'keep'
assert lib.g_key_file_get_string(f, b'SetIdentityResolvingKey#1', b'Key', None) == b'untouched'
lib.g_key_file_free(f)
