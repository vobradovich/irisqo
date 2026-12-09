using System.Security.Cryptography;
using System.Text;

namespace Irisqo.AspNetCore;

/// <summary>
/// The signature of a delivery (docs/callbacks.md#signature): HMAC-SHA256 of
/// <c>{id}.{timestamp}.{body}</c>, <c>v1,&lt;base64&gt;</c>, one per key.
/// </summary>
public static class IrisqoSignature
{
    private const long ToleranceSeconds = 5 * 60;

    /// <summary>The bytes of a key as the standard writes it: <c>whsec_</c> and base64 of 24 to 64 bytes.</summary>
    public static byte[] ParseKey(string key)
    {
        Span<byte> buffer = stackalloc byte[96];
        var text = key.StartsWith("whsec_", StringComparison.Ordinal) ? key["whsec_".Length..] : null;
        if (text is null || !Convert.TryFromBase64String(text, buffer, out var length) || length is < 24 or > 64)
            throw new FormatException("A signing key is whsec_ and the base64 of 24 to 64 bytes.");
        return buffer[..length].ToArray();
    }

    public static string Sign(byte[] key, string jobId, string timestamp, ReadOnlySpan<byte> body)
    {
        using var hmac = IncrementalHash.CreateHMAC(HashAlgorithmName.SHA256, key);
        hmac.AppendData(Encoding.ASCII.GetBytes($"{jobId}.{timestamp}."));
        hmac.AppendData(body);
        return "v1," + Convert.ToBase64String(hmac.GetHashAndReset());
    }

    /// <summary>True when one signature of the header matches one key and the time is within the tolerance.</summary>
    public static bool Verify(IReadOnlyList<byte[]> keys, string? jobId, string? timestamp, string? signatures,
        ReadOnlySpan<byte> body, DateTimeOffset now)
    {
        if (string.IsNullOrEmpty(jobId) || string.IsNullOrEmpty(signatures))
            return false;
        if (!long.TryParse(timestamp, System.Globalization.NumberStyles.None, null, out var seconds))
            return false;
        // seconds, not a date: a time past year 9999 would throw instead of failing the check
        if (Math.Abs(now.ToUnixTimeSeconds() - seconds) > ToleranceSeconds)
            return false;

        var given = signatures.Split(' ', StringSplitOptions.RemoveEmptyEntries).Select(Encoding.ASCII.GetBytes).ToArray();
        var matched = false;
        foreach (var key in keys)
        {
            var expected = Encoding.ASCII.GetBytes(Sign(key, jobId, timestamp, body));
            foreach (var signature in given)
            {
                // no early exit: the time does not tell which key or signature was close
                matched |= CryptographicOperations.FixedTimeEquals(expected, signature);
            }
        }
        return matched;
    }
}
