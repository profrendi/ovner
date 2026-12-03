//! Verifikasi tanda tangan RSA PKCS#1 v1.5 dengan SHA-256 (format tanda tangan berkas .crx
//! Chrome), murni Rust tanpa pustaka tambahan.
//!
//! Hanya memverifikasi (operasi kunci publik, tanpa rahasia), jadi tidak perlu waktu konstan.
//! Pustaka `rsa` sengaja tidak dipakai: menambah banyak dependensi dan membawa advisory
//! RUSTSEC-2023-0071 (tidak berlaku untuk verifikasi, tetapi muncul di setiap audit).

use sha2::{Digest, Sha256};

/// Awalan DigestInfo DER untuk SHA-256 (RFC 8017 §9.2).
const SHA256_DIGEST_INFO: [u8; 19] = [0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20];
/// OID rsaEncryption (1.2.840.113549.1.1.1).
const RSA_OID: [u8; 11] = [0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// Satu elemen DER: (tag, isi, sisa).
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let l0 = *b.get(1)? as usize;
    let (len, hdr) = if l0 < 0x80 {
        (l0, 2)
    } else {
        let n = l0 & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for &x in b.get(2..2 + n)? {
            len = (len << 8) | x as usize;
        }
        (len, 2 + n)
    };
    let end = hdr.checked_add(len)?;
    Some((tag, b.get(hdr..end)?, &b[end..]))
}

/// (n, e) dari kunci publik RSA berformat SubjectPublicKeyInfo DER (bentuk kunci di .crx).
fn spki_rsa(key: &[u8]) -> Option<(&[u8], u64)> {
    let (0x30, spki, _) = der(key)? else { return None };
    let (0x30, alg, rest) = der(spki)? else { return None };
    if !alg.starts_with(&RSA_OID) {
        return None;
    }
    let (0x03, bits, _) = der(rest)? else { return None };
    let (0, bits) = bits.split_first()? else { return None };
    let (0x30, seq, _) = der(bits)? else { return None };
    let (0x02, n, rest) = der(seq)? else { return None };
    let (0x02, e, _) = der(rest)? else { return None };
    let n = strip_zeros(n);
    let e = strip_zeros(e);
    if e.is_empty() || e.len() > 8 {
        return None;
    }
    let e = e.iter().fold(0u64, |a, &x| (a << 8) | x as u64);
    Some((n, e))
}

fn strip_zeros(b: &[u8]) -> &[u8] {
    let i = b.iter().position(|&x| x != 0).unwrap_or(b.len());
    &b[i..]
}

// ---- Bilangan besar (limb u32, little-endian, panjang tetap) ----

fn from_be(b: &[u8], limbs: usize) -> Vec<u32> {
    let mut out = vec![0u32; limbs];
    for (i, &x) in b.iter().rev().enumerate() {
        out[i / 4] |= (x as u32) << (8 * (i % 4));
    }
    out
}

fn to_be(a: &[u32], k: usize) -> Vec<u8> {
    (0..k).rev().map(|i| (a[i / 4] >> (8 * (i % 4))) as u8).collect()
}

fn geq(a: &[u32], b: &[u32]) -> bool {
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

/// a -= b (modulo 2^(32·len); sisa pinjaman dibuang).
fn sub_in(a: &mut [u32], b: &[u32]) {
    let mut borrow = 0i64;
    for i in 0..a.len() {
        let d = a[i] as i64 - b[i] as i64 - borrow;
        a[i] = d as u32;
        borrow = (d < 0) as i64;
    }
}

/// a += b, mengembalikan bit bawaan teratas.
fn add_in(a: &mut [u32], b: &[u32]) -> bool {
    let mut carry = 0u64;
    for i in 0..a.len() {
        let s = a[i] as u64 + b[i] as u64 + carry;
        a[i] = s as u32;
        carry = s >> 32;
    }
    carry != 0
}

/// a <<= 1, mengembalikan bit yang keluar.
fn shl1(a: &mut [u32]) -> bool {
    let mut carry = 0u32;
    for x in a.iter_mut() {
        let next = *x >> 31;
        *x = (*x << 1) | carry;
        carry = next;
    }
    carry != 0
}

/// a·b mod n (a, b < n), cara geser-dan-tambah: sederhana dan cukup cepat untuk verifikasi.
fn mulmod(a: &[u32], b: &[u32], n: &[u32]) -> Vec<u32> {
    let mut r = vec![0u32; n.len()];
    for i in (0..n.len() * 32).rev() {
        if shl1(&mut r) || geq(&r, n) {
            sub_in(&mut r, n);
        }
        if (a[i / 32] >> (i % 32)) & 1 == 1 && (add_in(&mut r, b) || geq(&r, n)) {
            sub_in(&mut r, n);
        }
    }
    r
}

fn modpow(base: &[u32], e: u64, n: &[u32]) -> Vec<u32> {
    let mut r = vec![0u32; n.len()];
    r[0] = 1;
    for i in (0..64 - e.leading_zeros()).rev() {
        r = mulmod(&r, &r, n);
        if (e >> i) & 1 == 1 {
            r = mulmod(&r, base, n);
        }
    }
    r
}

/// Periksa tanda tangan RSASSA-PKCS1-v1_5 SHA-256 atas `msg` dengan kunci publik `key`
/// (SubjectPublicKeyInfo DER). `msg` berupa beberapa potong yang disambung berurutan.
pub fn verify_pkcs1_sha256(key: &[u8], msg: &[&[u8]], sig: &[u8]) -> bool {
    let Some((n, e)) = spki_rsa(key) else { return false };
    // Kunci 1024–8192 bit, eksponen ganjil kecil (Chrome: 65537).
    if n.len() < 128 || n.len() > 1024 || n[n.len() - 1] & 1 == 0 || e < 3 || e & 1 == 0 || e > u32::MAX as u64 {
        return false;
    }
    let k = n.len();
    if sig.len() != k {
        return false;
    }
    let limbs = k.div_ceil(4);
    let nn = from_be(n, limbs);
    let s = from_be(sig, limbs);
    if geq(&s, &nn) {
        return false;
    }
    let em = to_be(&modpow(&s, e, &nn), k);
    let mut h = Sha256::new();
    for part in msg {
        h.update(part);
    }
    let hash = h.finalize();
    // EM = 00 01 FF…FF 00 DigestInfo hash; dibandingkan utuh, byte demi byte.
    let t_len = SHA256_DIGEST_INFO.len() + hash.len();
    if k < t_len + 11 {
        return false;
    }
    let mut want = vec![0xffu8; k];
    want[0] = 0;
    want[1] = 1;
    want[k - t_len - 1] = 0;
    want[k - t_len..k - hash.len()].copy_from_slice(&SHA256_DIGEST_INFO);
    want[k - hash.len()..].copy_from_slice(&hash);
    em == want
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilangan_besar() {
        // 7·9 mod 11 = 8; 3^5 mod 7 = 5.
        assert_eq!(mulmod(&[7], &[9], &[11]), vec![8]);
        assert_eq!(modpow(&[3], 5, &[7]), vec![5]);
        // Melewati batas limb: (2^32-1)^2 mod (2^61-1).
        let n = [0xffff_ffff, 0x1fff_ffff];
        let a = [0xffff_ffff, 0];
        let want = ((0xffff_ffffu128 * 0xffff_ffffu128) % ((1u128 << 61) - 1)) as u64;
        let got = mulmod(&a, &a, &n);
        assert_eq!(got[0] as u64 | (got[1] as u64) << 32, want);
    }

    #[test]
    fn der_dan_kunci_rusak_ditolak() {
        assert!(spki_rsa(b"").is_none());
        assert!(spki_rsa(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]).is_none());
        assert!(!verify_pkcs1_sha256(b"bukan kunci", &[b"x"], &[0; 256]));
    }
}
