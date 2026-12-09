using System.Security.Claims;
using System.Text;
using Irisqo.AspNetCore;

namespace Shop.Tests;

public sealed class SignatureTests
{
    private static readonly byte[] Key = IrisqoSignature.ParseKey(IrisqoStack.SigningKey);
    private static readonly byte[] OtherKey = new byte[32];
    private static readonly DateTimeOffset Now = DateTimeOffset.FromUnixTimeSeconds(1_800_000_000);
    private static readonly byte[] Body = Encoding.UTF8.GetBytes("""{"order_id":7}""");

    private static string Signed(byte[] key, long at = 1_800_000_000) => IrisqoSignature.Sign(key, "42", at.ToString(), Body);

    [Test]
    public async Task ADeliverySignedWithAKnownKeyPasses()
    {
        await Assert.That(IrisqoSignature.Verify([Key], "42", "1800000000", Signed(Key), Body, Now)).IsTrue();
    }

    [Test]
    public async Task OneSignatureOfARotationIsEnough()
    {
        var header = $"{Signed(OtherKey)} {Signed(Key)}";

        await Assert.That(IrisqoSignature.Verify([Key], "42", "1800000000", header, Body, Now)).IsTrue();
    }

    [Test]
    public async Task AChangedBodyOrIdFails()
    {
        await Assert.That(IrisqoSignature.Verify([Key], "42", "1800000000", Signed(Key), Encoding.UTF8.GetBytes("""{"order_id":8}"""), Now)).IsFalse();
        await Assert.That(IrisqoSignature.Verify([Key], "43", "1800000000", Signed(Key), Body, Now)).IsFalse();
    }

    [Test]
    public async Task ATimeMoreThanFiveMinutesAwayFailsEitherWay()
    {
        await Assert.That(IrisqoSignature.Verify([Key], "42", "1799999600", Signed(Key, 1_799_999_600), Body, Now)).IsFalse();
        await Assert.That(IrisqoSignature.Verify([Key], "42", "1800000400", Signed(Key, 1_800_000_400), Body, Now)).IsFalse();
        await Assert.That(IrisqoSignature.Verify([Key], "42", "1799999800", Signed(Key, 1_799_999_800), Body, Now)).IsTrue();
        await Assert.That(IrisqoSignature.Verify([Key], "42", "99999999999999", Signed(Key, 99_999_999_999_999), Body, Now)).IsFalse();
    }

    [Test]
    public async Task AMissingHeaderFails()
    {
        await Assert.That(IrisqoSignature.Verify([Key], null, "1800000000", Signed(Key), Body, Now)).IsFalse();
        await Assert.That(IrisqoSignature.Verify([Key], "42", null, Signed(Key), Body, Now)).IsFalse();
        await Assert.That(IrisqoSignature.Verify([Key], "42", "1800000000", null, Body, Now)).IsFalse();
    }

    [Test]
    public async Task OnlyTheSchemeOfIrisqoGivesTheIdOfADelivery()
    {
        var claim = new Claim(IrisqoAuthenticationExtensions.DeliveryIdClaim, "42");
        var irisqo = new ClaimsPrincipal(new ClaimsIdentity([claim], IrisqoAuthenticationExtensions.Scheme));
        var other = new ClaimsPrincipal(new ClaimsIdentity([claim], "Bearer"));

        await Assert.That(irisqo.IrisqoDeliveryId()).IsEqualTo("42");
        await Assert.That(other.IrisqoDeliveryId()).IsNull();
    }

    [Test]
    public async Task AKeyOfTheWrongSizeIsRefused()
    {
        await Assert.That(() => IrisqoSignature.ParseKey("whsec_" + Convert.ToBase64String(new byte[8]))).Throws<FormatException>();
        await Assert.That(() => IrisqoSignature.ParseKey("whsec_not base64")).Throws<FormatException>();
    }
}
