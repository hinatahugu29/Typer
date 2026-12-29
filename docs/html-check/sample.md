---
title: HTMLタグ対応の確認用サンプル
paper: A4
orientation: portrait
margin: 20mm
font-size: 10.5pt
line-height: 1.6
font: gothic
accent-color: #1a73e8
---

# HTMLタグ対応の確認用サンプル

この原稿は、HTMLタグが **PDF・HTML・Word** の3形式で同じ見た目になるかを確かめるためのものです。各形式で書き出して見比べてください。

## 1. 文字の装飾

- 太字・斜体・取り消し線：<b>太字</b>、<strong>強調</strong>、<i>斜体</i>、<em>強調斜体</em>、<s>取り消し</s>、<del>削除</del>
- 下線と蛍光ペン：<u>下線</u>、<ins>挿入</ins>、<mark>黄色の蛍光ペン</mark>
- 大きさ：<small>少し小さい文字</small>と<big>少し大きい文字</big>
- コード：<code>cargo test</code>、キー操作 <kbd>Ctrl</kbd>+<kbd>P</kbd>
- リンク：<a href="https://typst.app/">Typstの公式サイト</a>

## 2. 上付き・下付き

- 化学式：H<sub>2</sub>O、CO<sub>2</sub>、SO<sub>4</sub><sup>2−</sup>
- 単位と累乗：10<sup>3</sup> m<sup>2</sup>、E = mc<sup>2</sup>
- 注記番号のような使い方：重要事項<sup>※1</sup>

## 3. ルビ

<ruby>稟議<rt>りんぎ</rt></ruby>書を提出し、<ruby>漢<rt>かん</rt>字<rt>じ</rt></ruby>のように1文字ずつ振ることもできます。<ruby>東京<rp>(</rp><rt>とうきょう</rt><rp>)</rp></ruby>のように `<rp>` を書いても、括弧は表示されません。

## 4. span と font による色・サイズ・フォント

- 色：<span style="color: red">赤（{red} と同じ色）</span>、<span style="color: navy">紺色</span>、<span style="color: rgb(0, 128, 128)">rgb() 指定</span>、<span style="color: #8430ce">16進指定</span>
- 背景色：<span style="background-color: #e8f0fe">薄い青の背景</span>
- サイズ：<span style="font-size: 16px">16px（12ptに換算）</span>、<span style="font-size: 14pt">14pt</span>
- 太さ・斜体・線：<span style="font-weight: bold; color: #c5221f">太字の赤</span>、<span style="font-style: italic">斜体</span>、<span style="text-decoration: line-through">取り消し線</span>
- フォント：<span style="font-family: 'Yu Mincho', serif">游明朝で表示</span>、<span style="font-family: Meiryo">メイリオで表示</span>
- 古い書き方：<font color="green" size="4">font タグの緑・13.5pt</font>
- Markdownとの組み合わせ：<span style="color: #188038">**太字**と`コード`を含む緑の文字</span>

## 5. 段落の配置と書式

<p align="center">p タグの align="center" で中央寄せ</p>

<p style="text-align: right">style の text-align: right で右寄せ</p>

<div style="margin-left: 20mm; color: #5f6368; line-height: 1.2">margin-left: 20mm で字下げし、色を灰色に、行間を1.2に詰めた段落です。長い文章を書いたときに、2行目以降も同じだけ字下げされているかを確認してください。</div>

<center>center タグでの中央寄せ</center>

## 6. Markdownを囲む div

開始タグと終了タグの前後に空行を入れると、中のMarkdownにも書式が付きます。

<div align="right">

**右寄せ**になった段落です。

2025年12月29日　総務部

</div>

<div style="color: #1a73e8">

### 青い見出し

囲んだ範囲の見出しと段落が、すべて青になります。

</div>

## 7. 引用・リスト・用語集

<blockquote>HTMLの blockquote で書いた引用です。</blockquote>

<ol start="3">
  <li>3番から始まる番号付きリスト</li>
  <li>入れ子のリスト
    <ul>
      <li>子の項目A</li>
      <li>子の項目B</li>
    </ul>
  </li>
</ol>

<dl>
  <dt>稟議</dt>
  <dd>担当者が作成した案を、関係者に回して承認を得ること。</dd>
  <dt>決裁</dt>
  <dd>権限を持つ人が、案の採否を決めること。</dd>
</dl>

## 8. 表（セル結合）

<table>
  <caption>部署別の予算（HTMLの表）</caption>
  <tr><th>部署</th><th colspan="2">予算（千円）</th></tr>
  <tr><td rowspan="2">営業部</td><td>上期</td><td align="right">1,200</td></tr>
  <tr><td>下期</td><td align="right">1,500</td></tr>
  <tr><td>総務部</td><td>通期</td><td align="right">800</td></tr>
</table>

## 9. 折りたたみ・コード・罫線

<details>
<summary>補足（HTML出力でも折りたたまず表示）</summary>

details と summary で書いた部分です。PDFやWordでは折りたためないため、3形式とも開いた状態で表示します。

</details>

<pre>
pre タグの中は
    空白も改行も
そのまま表示されます
</pre>

<hr>

<!-- このコメントはどの形式にも出力されません -->

## 10. 改ページ

次の行で改ページします。

<div style="page-break-before: always"></div>

## 11. 警告が出る例

ここから下は、わざと対応していない書き方をしています。エディタの「書き方の確認」に警告が出ることを確かめてください。

- <marquee>対応していないタグ（中の文字だけ表示）</marquee>
- <span class="note">class は反映されない</span>
- <span style="display: flex; color: red">display は対応していない（色だけ効く）</span>
- <span style="color: そらいろ">読み取れない色</span>

<iframe src="https://example.com/">iframe は中身ごと省かれる</iframe>
